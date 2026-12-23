//! The aegis supply-chain gate.
//!
//! Runs after `download_pkgbuilds` and before `pre_build_command`: the last
//! point in the install path where every AUR PKGBUILD is on disk and
//! nothing from it has executed yet. See AEGIS-PLAN.txt §2.
//!
//! Everything the scanner needs is already in memory at that point, so the
//! gate makes no network calls of its own. One subprocess per transaction,
//! not per package.
//!
//! Policy:
//!   - `block`  → print findings, abort the transaction
//!   - `warn`   → print findings, prompt
//!   - `allow`  → silent
//!
//! Fails **open**. A missing binary, a timeout, or unparseable output must
//! never brick an install — but it always says how many packages went
//! unscanned. A gate that can silently do nothing is worse than no gate.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ansiterm::Style;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tr::tr;

use crate::config::{AegisGate, Config};
use crate::fmt::print_indent;
use crate::util::ask;

#[derive(Serialize)]
struct Request<'a> {
    packages: Vec<ReqPkg<'a>>,
}

#[derive(Serialize)]
struct ReqPkg<'a> {
    name: &'a str,
    dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maintainer: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    votes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_of_date: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_submitted: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_modified: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_dates: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    now: Option<i64>,
}

#[derive(Deserialize)]
struct Report {
    results: Vec<PkgResult>,
}

#[derive(Deserialize)]
struct PkgResult {
    package: String,
    verdict: String,
    #[serde(default)]
    findings: Vec<Finding>,
}

#[derive(Deserialize)]
struct Finding {
    severity: String,
    rule: String,
    #[serde(rename = "where")]
    where_: String,
    message: String,
    #[serde(default)]
    evidence: String,
}

/// One package to scan. `dir` is resolved by the caller because AUR and
/// pkgbuild-repo targets live in different trees (AEGIS-PLAN.txt §4.3).
pub struct Target<'a> {
    pub name: &'a str,
    pub dir: std::path::PathBuf,
    pub maintainer: Option<&'a str>,
    pub votes: Option<u64>,
    pub out_of_date: Option<u64>,
    /// AUR RPC FirstSubmitted. Server-side, so the maintainer cannot forge
    /// it — which is what lets the scanner catch a force-pushed history.
    pub first_submitted: Option<i64>,
    /// AUR RPC LastModified. The scanner logs it next to the clone's HEAD
    /// date (qwexvf/aegis-cli#133) to measure how far the two drift right
    /// after a fetch, before any rule depends on it.
    pub last_modified: Option<u64>,
}

/// Run the gate over `targets`. Returns `Ok(())` to continue the
/// transaction, `Err` to abort it.
pub fn gate(config: &Config, targets: &[Target<'_>]) -> Result<()> {
    if config.aegis_gate == AegisGate::Off || targets.is_empty() {
        return Ok(());
    }
    let c = config.color;

    println!();
    println!(
        "{} {}",
        c.action.paint("::"),
        c.bold
            .paint(tr!("aegis: scanning {} packages", targets.len()))
    );

    let report = match run_scanner(config, targets) {
        Ok(r) => r,
        Err(e) => {
            // Fail open, loudly. The count is the important part — a user
            // must never conclude "no findings" from "never ran".
            eprintln!("{} {}", c.error.paint(tr!("error:")), tr!("aegis: {}", e));
            eprintln!(
                "{} {}",
                c.warning.paint(tr!("warning:")),
                tr!(
                    "{} packages went unscanned — no supply-chain checks were applied",
                    targets.len()
                )
            );
            return Ok(());
        }
    };

    let names: Vec<&str> = targets.iter().map(|t| t.name).collect();
    apply_outcome(config, &report, &names)
}

/// Scan downloaded package sources after `makepkg --verifysource` and before
/// `pkgver()` or package build runs. Same policy and fail-open contract as `gate`.
pub fn gate_sources(config: &Config, targets: &[(String, std::path::PathBuf)]) -> Result<()> {
    if config.aegis_gate == AegisGate::Off || targets.is_empty() {
        return Ok(());
    }
    let c = config.color;
    println!();
    println!(
        "{} {}",
        c.action.paint("::"),
        c.bold.paint(tr!(
            "aegis: scanning sources for {} packages",
            targets.len()
        ))
    );

    let report = match run_sources_scanner(config, targets) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "{} {}",
                c.warning.paint(tr!("warning:")),
                tr!(
                    "aegis: source scan failed ({}) — continuing without scanning sources",
                    e
                )
            );
            eprintln!(
                "{} {}",
                c.warning.paint(tr!("warning:")),
                tr!("{} packages went unscanned", targets.len())
            );
            return Ok(());
        }
    };

    let names: Vec<&str> = targets.iter().map(|(n, _)| n.as_str()).collect();
    apply_outcome(config, &report, &names)
}

fn apply_outcome(config: &Config, report: &Report, expected: &[&str]) -> Result<()> {
    let c = config.color;
    let Outcome {
        blocked,
        warned,
        clean,
        missing,
    } = classify_names(report, expected);

    for res in &report.results {
        match res.verdict.as_str() {
            "block" => print_pkg(config, res, c.error),
            "warn" => print_pkg(config, res, c.warning),
            _ => {}
        }
    }

    if clean > 0 {
        println!("  {}", tr!("{} packages clean", clean));
    }
    if missing > 0 {
        eprintln!(
            "{} {}",
            c.warning.paint(tr!("warning:")),
            tr!("{} packages went unscanned", missing)
        );
    }

    // AegisGate=warn downgrades block to a prompt; it never aborts.
    if config.aegis_gate == AegisGate::Block && !blocked.is_empty() {
        anyhow::bail!(tr!(
            "aegis blocked {} package(s): {}. Re-run with --noaegis to override.",
            blocked.len(),
            blocked.join(", ")
        ));
    }

    if !blocked.is_empty() || !warned.is_empty() {
        let n = blocked.len() + warned.len();
        if !ask(
            config,
            &tr!("{} packages have findings. Continue?", n),
            true,
        ) {
            anyhow::bail!(tr!("aborted by user"));
        }
    }
    Ok(())
}

/// Inspect BUILT packages just before `pacman -U` runs them.
///
/// This is the second gate. The first one reads the PKGBUILD, which a build
/// can trivially outrun: fetch a payload from a legitimate host, or drop it
/// from the .install script, and the text looks ordinary. Whatever the build
/// actually produced has to appear in the package's own file list, and that
/// is what this sees — pacman hooks, setuid bits, writes into a home
/// directory, sudoers drop-ins, ld.so.preload.
///
/// Same policy and same fail-open contract as the source gate.
pub fn gate_built(config: &Config, paths: &[String]) -> Result<()> {
    if config.aegis_gate == AegisGate::Off || paths.is_empty() {
        return Ok(());
    }
    let c = config.color;
    println!();
    println!(
        "{} {}",
        c.action.paint("::"),
        c.bold
            .paint(tr!("aegis: inspecting {} built packages", paths.len()))
    );

    let mut blocked = Vec::new();
    let mut flagged = 0usize;
    let mut unscanned = 0usize;

    for path in paths {
        match inspect_one(config, path) {
            Ok(res) => match res.verdict.as_str() {
                "block" => {
                    print_pkg(config, &res, c.error);
                    blocked.push(res.package.clone());
                }
                "warn" => {
                    print_pkg(config, &res, c.warning);
                    flagged += 1;
                }
                _ => {}
            },
            Err(e) => {
                unscanned += 1;
                eprintln!(
                    "{} {}",
                    c.warning.paint(tr!("warning:")),
                    tr!("aegis: {} went uninspected: {}", path, e)
                );
            }
        }
    }

    if unscanned > 0 {
        eprintln!(
            "{} {}",
            c.warning.paint(tr!("warning:")),
            tr!("{} built packages went uninspected", unscanned)
        );
    }

    if config.aegis_gate == AegisGate::Block && !blocked.is_empty() {
        anyhow::bail!(tr!(
            "aegis blocked {} built package(s): {}. Nothing was installed.",
            blocked.len(),
            blocked.join(", ")
        ));
    }
    if !blocked.is_empty() || flagged > 0 {
        let n = blocked.len() + flagged;
        if !ask(
            config,
            &tr!("{} built packages have findings. Install anyway?", n),
            true,
        ) {
            anyhow::bail!(tr!("aborted by user"));
        }
    }
    Ok(())
}

fn inspect_one(config: &Config, path: &str) -> Result<PkgResult> {
    let out = Command::new(&config.aegis_bin)
        .args(["aur", "inspect", "--json", path])
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| tr!("could not run {}", config.aegis_bin))?;
    // Exit 1 just means "block verdict"; the report is still on stdout.
    // Anything else is a scanner failure and must not be read as clean.
    let code = out.status.code().unwrap_or(-1);
    if code != 0 && code != 1 {
        anyhow::bail!(tr!("scanner exited with {}", code));
    }
    let report: Report = serde_json::from_slice(&out.stdout).context("parse aegis output")?;
    report
        .results
        .into_iter()
        .next()
        .context("empty aegis report")
}

/// What the report means for the transaction, independent of rendering.
#[derive(Debug, Default, PartialEq, Eq)]
struct Outcome {
    blocked: Vec<String>,
    warned: Vec<String>,
    clean: usize,
    /// Targets the scanner returned no result for. Unscanned, not clean —
    /// the distinction is the whole point of reporting it.
    missing: usize,
}

#[cfg_attr(not(test), allow(dead_code))]
fn classify(report: &Report, targets: &[Target<'_>]) -> Outcome {
    let expected: Vec<&str> = targets.iter().map(|t| t.name).collect();
    classify_names(report, &expected)
}

fn classify_names(report: &Report, expected: &[&str]) -> Outcome {
    let mut out = Outcome {
        missing: expected
            .iter()
            .filter(|name| !report.results.iter().any(|r| r.package == **name))
            .count(),
        ..Default::default()
    };
    for res in &report.results {
        match res.verdict.as_str() {
            "block" => out.blocked.push(res.package.clone()),
            "warn" => out.warned.push(res.package.clone()),
            // An unrecognised verdict is treated as clean rather than
            // fatal: a newer scanner adding a verdict name must not brick
            // installs on an older paru.
            _ => out.clean += 1,
        }
    }
    out
}

fn print_pkg(config: &Config, res: &PkgResult, style: Style) {
    let c = config.color;
    println!(
        "{} {} {}",
        c.action.paint("::"),
        c.bold.paint(&res.package),
        style.paint(res.verdict.to_uppercase())
    );
    // Most severe first so a critical cannot scroll away behind noise.
    let mut findings: Vec<&Finding> = res.findings.iter().collect();
    findings.sort_by_key(|f| std::cmp::Reverse(severity_rank(&f.severity)));

    for f in findings {
        let sev = match f.severity.as_str() {
            "critical" | "high" => c.error,
            "medium" => c.warning,
            _ => Style::new(),
        };
        println!(
            "     {} {} {}",
            sev.paint(format!("{:<8}", f.severity)),
            c.bold.paint(&f.rule),
            f.where_
        );
        // Wrap the message at the terminal width rather than letting it
        // run off the edge; evidence stays on one line so it can be copied.
        print!("{:>15}", "");
        print_indent(
            Style::new(),
            15,
            15,
            config.cols,
            " ",
            f.message.split_whitespace(),
        );
        if !f.evidence.is_empty() {
            println!("{:>15}{}", "", Style::new().dimmed().paint(&f.evidence));
        }
    }
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "critical" => 3,
        "high" => 2,
        "medium" => 1,
        _ => 0,
    }
}

fn run_scanner(config: &Config, targets: &[Target<'_>]) -> Result<Report> {
    let req = Request {
        packages: targets
            .iter()
            .map(|t| {
                let (commit_dates, root_count) = git_history(config, &t.dir);
                ReqPkg {
                    name: t.name,
                    dir: t.dir.to_string_lossy().into_owned(),
                    prev_files: prev_files(config, &t.dir),
                    maintainer: t.maintainer,
                    votes: t.votes,
                    out_of_date: t.out_of_date,
                    first_submitted: t.first_submitted,
                    last_modified: t.last_modified,
                    commit_dates,
                    root_count,
                    now: unix_now(),
                }
            })
            .collect(),
    };
    let payload = serde_json::to_vec(&req).context("encode aegis request")?;

    let mut child = Command::new(&config.aegis_bin)
        .args(["aur", "gate"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| tr!("could not run {}", config.aegis_bin))?;

    child
        .stdin
        .take()
        .context("aegis stdin")?
        .write_all(&payload)
        .context("write aegis request")?;

    wait_and_read(config, child, false)
}

fn run_sources_scanner(
    config: &Config,
    targets: &[(String, std::path::PathBuf)],
) -> Result<Report> {
    let child = Command::new(&config.aegis_bin)
        .args(["aur", "sources", "--json"])
        .args(targets.iter().map(|(_, dir)| dir))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| tr!("could not run {}", config.aegis_bin))?;
    wait_and_read(config, child, true)
}

fn wait_and_read(
    config: &Config,
    mut child: std::process::Child,
    accept_exit_one: bool,
) -> Result<Report> {
    // Poll rather than wait() so a hung scanner cannot stall the install
    // forever. AegisTimeout=0 disables the timeout.
    let deadline = Duration::from_secs(config.aegis_timeout);
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().context("wait for aegis")? {
            let code = status.code().unwrap_or(-1);
            if code != 0 && !(accept_exit_one && code == 1) {
                anyhow::bail!(tr!("scanner exited with {}", status));
            }
            break;
        }
        if config.aegis_timeout > 0 && start.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(tr!("timed out after {}s", config.aegis_timeout));
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut child.stdout.take().context("aegis stdout")?, &mut out)
        .context("read aegis output")?;
    serde_json::from_slice(&out).context("parse aegis output")
}

/// Commit timestamps (newest first) and the root-commit count, for the
/// scanner's history-integrity rules. These work on a first install because
/// they check the attacker-writable git history against `FirstSubmitted`,
/// which only the AUR server can set.
fn git_history(config: &Config, dir: &Path) -> (Option<Vec<i64>>, Option<usize>) {
    let log = Command::new(&config.git_bin)
        .current_dir(dir)
        .args(["log", "--format=%at"])
        .output()
        .ok();
    let dates = log.filter(|o| o.status.success()).map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.trim().parse::<i64>().ok())
            .collect::<Vec<_>>()
    });
    let roots = Command::new(&config.git_bin)
        .current_dir(dir)
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().count());
    (dates.filter(|d| !d.is_empty()), roots)
}

fn unix_now() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// Files present in the previous revision, so the scanner's diff rules can
/// tell a newly-added blob from one that was always there. `None` when
/// there is no previous revision to compare against — the diff rules then
/// stay quiet rather than flagging every file as new.
fn prev_files(config: &Config, dir: &Path) -> Option<Vec<String>> {
    let out = Command::new(&config.git_bin)
        .current_dir(dir)
        .args(["ls-tree", "--name-only", "-r", "HEAD~1"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None; // shallow clone, or the very first revision
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.to_string())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str) -> Target<'_> {
        Target {
            name,
            dir: std::path::PathBuf::from("/nonexistent"),
            maintainer: None,
            votes: None,
            out_of_date: None,
            first_submitted: None,
            last_modified: None,
        }
    }

    fn report(pairs: &[(&str, &str)]) -> Report {
        Report {
            results: pairs
                .iter()
                .map(|(p, v)| PkgResult {
                    package: (*p).to_string(),
                    verdict: (*v).to_string(),
                    findings: Vec::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn last_modified_goes_out_under_the_scanner_field_name() {
        // aegis rejects unknown fields, so a misspelt key would fail the
        // whole gate rather than just drop the value.
        let pkg = |last_modified| ReqPkg {
            name: "a",
            dir: "/nonexistent".into(),
            prev_files: None,
            maintainer: None,
            votes: None,
            out_of_date: None,
            first_submitted: None,
            last_modified,
            commit_dates: None,
            root_count: None,
            now: None,
        };
        let v = serde_json::to_value(pkg(Some(1_785_000_000))).unwrap();
        assert_eq!(v["last_modified"], 1_785_000_000);
        let v = serde_json::to_value(pkg(None)).unwrap();
        assert!(v.get("last_modified").is_none(), "{v}");
    }

    #[test]
    fn classify_splits_by_verdict() {
        let r = report(&[("a", "block"), ("b", "warn"), ("c", "allow")]);
        let t = [target("a"), target("b"), target("c")];
        let o = classify(&r, &t);
        assert_eq!(o.blocked, ["a"]);
        assert_eq!(o.warned, ["b"]);
        assert_eq!(o.clean, 1);
        assert_eq!(o.missing, 0);
    }

    #[test]
    fn unreported_target_counts_as_missing_not_clean() {
        // The failure that would matter most: a package silently skipped
        // must never be presented as scanned-and-fine.
        let r = report(&[("a", "allow")]);
        let t = [target("a"), target("ghost")];
        let o = classify(&r, &t);
        assert_eq!(o.missing, 1);
        assert_eq!(o.clean, 1);
    }

    #[test]
    fn unknown_verdict_is_not_fatal() {
        // Forward compatibility: a newer scanner verdict must not brick an
        // older paru.
        let o = classify(&report(&[("a", "quarantine")]), &[target("a")]);
        assert!(o.blocked.is_empty());
        assert_eq!(o.clean, 1);
    }

    #[test]
    fn report_json_parses_the_scanner_contract() {
        let raw = r#"{"results":[{"package":"p","verdict":"block","findings":[
            {"severity":"critical","rule":"privilege-escalation-in-build",
             "where":"PKGBUILD:build()","message":"m","evidence":"sudo x"}]}]}"#;
        let r: Report = serde_json::from_str(raw).unwrap();
        assert_eq!(r.results[0].verdict, "block");
        assert_eq!(
            r.results[0].findings[0].rule,
            "privilege-escalation-in-build"
        );
        assert_eq!(r.results[0].findings[0].where_, "PKGBUILD:build()");
    }

    #[test]
    fn findings_may_be_absent() {
        let r: Report =
            serde_json::from_str(r#"{"results":[{"package":"p","verdict":"allow"}]}"#).unwrap();
        assert!(r.results[0].findings.is_empty());
    }

    #[test]
    fn severity_ranks_critical_highest() {
        assert!(severity_rank("critical") > severity_rank("high"));
        assert!(severity_rank("high") > severity_rank("medium"));
        assert!(severity_rank("medium") > severity_rank("info"));
        assert_eq!(severity_rank("nonsense"), 0);
    }

    #[test]
    fn classify_names_handles_sources_report() {
        let raw = r#"{"results":[
            {"package":"pkg-a","verdict":"allow","findings":[]},
            {"package":"pkg-b","verdict":"warn","findings":[
                {"severity":"high","rule":"source-scan-incomplete","where":"sources","message":"partial"}
            ]}
        ]}"#;
        let r: Report = serde_json::from_str(raw).unwrap();
        let o = classify_names(&r, &["pkg-a", "pkg-b", "pkg-c"]);
        assert_eq!(o.clean, 1);
        assert_eq!(o.warned, ["pkg-b"]);
        assert!(o.blocked.is_empty());
        assert_eq!(o.missing, 1);
    }
}
