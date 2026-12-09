//! Running the Lighthouse CLI (a Node program) against the Chrome this server already controls,
//! and condensing its JSON report.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use rmcp::schemars;
use serde_json::Value;

/// A full Lighthouse run loads the page several times under throttling.
const RUN_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_OPPORTUNITIES: usize = 8;

const METRICS: &[&str] = &[
    "first-contentful-paint",
    "largest-contentful-paint",
    "total-blocking-time",
    "cumulative-layout-shift",
    "speed-index",
    "interactive",
];

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum FormFactor {
    /// Emulated mid-tier phone on throttled 4G (Lighthouse's default)
    #[default]
    Mobile,
    /// Desktop viewport with light throttling
    Desktop,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    Performance,
    Accessibility,
    BestPractices,
    Seo,
}

impl Category {
    fn id(self) -> &'static str {
        match self {
            Category::Performance => "performance",
            Category::Accessibility => "accessibility",
            Category::BestPractices => "best-practices",
            Category::Seo => "seo",
        }
    }
}

#[derive(Debug)]
pub struct Run<'a> {
    pub url: &'a str,
    /// Remote debugging port of the Chrome to audit in.
    pub port: u16,
    pub form_factor: FormFactor,
    pub categories: &'a [Category],
    /// Report path without extension; `.report.json` and `.report.html` are appended.
    pub base: &'a Path,
    /// Explicit path to the lighthouse executable.
    pub executable: Option<&'a Path>,
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// The program and leading arguments that start Lighthouse: the explicit executable, else
/// `lighthouse` from PATH, else `npx lighthouse`.
fn launcher(explicit: Option<&Path>) -> anyhow::Result<(PathBuf, Vec<OsString>)> {
    if let Some(path) = explicit {
        return Ok((path.to_owned(), Vec::new()));
    }
    if let Some(path) = find_on_path("lighthouse") {
        return Ok((path, Vec::new()));
    }
    if let Some(npx) = find_on_path("npx") {
        return Ok((npx, vec!["--yes".into(), "lighthouse".into()]));
    }
    bail!(
        "Lighthouse is not installed. Install Node.js and run `npm install -g lighthouse`, or \
         start the server with --lighthouse-path."
    )
}

fn arguments(run: &Run) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        run.url.into(),
        format!("--port={}", run.port).into(),
        "--output=json".into(),
        "--output=html".into(),
        "--quiet".into(),
        "--no-enable-error-reporting".into(),
    ];
    let mut output_path = OsString::from("--output-path=");
    output_path.push(run.base);
    args.push(output_path);
    if run.form_factor == FormFactor::Desktop {
        args.push("--preset=desktop".into());
    }
    if !run.categories.is_empty() {
        let ids: Vec<_> = run.categories.iter().map(|c| c.id()).collect();
        args.push(format!("--only-categories={}", ids.join(",")).into());
    }
    args
}

/// Run Lighthouse and return a summary of the report it wrote.
pub async fn run(run: Run<'_>) -> anyhow::Result<String> {
    let mut report = run_once(&run).await?;
    // Lighthouse occasionally can't read its own trace ("Unable to determine tid for renderer
    // process") when the tab it opens lands in a renderer that an earlier trace touched. The
    // next run gets a fresh renderer, so one retry clears it.
    if is_unscored(&report) && report["runtimeError"]["message"].is_null() {
        tracing::info!("Lighthouse audits failed to run, retrying once");
        report = run_once(&run).await?;
    }

    let summary = format!(
        "{}\n\nFull report: {}\nRaw data: {}",
        summarize(&report),
        with_suffix(run.base, ".report.html").display(),
        with_suffix(run.base, ".report.json").display()
    );
    // A run that could not measure the page is a failure, even though a report was written.
    if is_failed(&report) {
        bail!("{summary}");
    }
    Ok(summary)
}

/// Run Lighthouse and return the JSON report it wrote.
async fn run_once(run: &Run<'_>) -> anyhow::Result<Value> {
    let (program, prefix) = launcher(run.executable)?;
    let child = tokio::process::Command::new(&program)
        .args(prefix)
        .args(arguments(run))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // Lighthouse must not be left running if the tool call times out or is cancelled.
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Failed to start {}", program.display()))?;

    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow!(
                "Lighthouse did not finish within {}s",
                RUN_TIMEOUT.as_secs()
            )
        })?
        .context("Failed to wait for Lighthouse")?;

    let json_path = with_suffix(run.base, ".report.json");
    let report = std::fs::read(&json_path).ok();
    let Some(report) = report else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<_> = stderr.lines().rev().take(15).collect();
        bail!(
            "Lighthouse failed ({}) without writing a report:\n{}",
            output.status,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    };
    serde_json::from_slice(&report).context("Lighthouse wrote invalid JSON")
}

fn with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Whether Lighthouse failed to audit the page or to score a category.
fn is_failed(report: &Value) -> bool {
    !report["runtimeError"]["message"].is_null() || is_unscored(report)
}

fn is_unscored(report: &Value) -> bool {
    report["categories"]
        .as_object()
        .is_some_and(|c| c.values().any(|category| category["score"].is_null()))
}

/// Scores, lab metrics and the worst audits of a Lighthouse JSON report.
pub fn summarize(report: &Value) -> String {
    let mut out = format!(
        "Lighthouse {} report for {} ({})",
        report["lighthouseVersion"].as_str().unwrap_or("?"),
        report["finalDisplayedUrl"]
            .as_str()
            .or(report["requestedUrl"].as_str())
            .unwrap_or("?"),
        report["configSettings"]["formFactor"]
            .as_str()
            .unwrap_or("?"),
    );

    if let Some(message) = report["runtimeError"]["message"].as_str() {
        out.push_str(&format!(
            "\n\nLighthouse could not audit the page: {message}"
        ));
    }
    for warning in report["runWarnings"].as_array().into_iter().flatten() {
        if let Some(warning) = warning.as_str() {
            out.push_str(&format!("\nWarning: {warning}"));
        }
    }

    let empty = serde_json::Map::new();
    let categories = report["categories"].as_object().unwrap_or(&empty);
    if !categories.is_empty() {
        out.push_str("\n\nScores (0-100):");
        for category in categories.values() {
            let score = match category["score"].as_f64() {
                Some(score) => format!("{:.0}", score * 100.0),
                None => "n/a".into(),
            };
            out.push_str(&format!(
                "\n- {}: {score}",
                category["title"].as_str().unwrap_or("?")
            ));
        }
    }

    let audits = &report["audits"];

    // Audits that crashed are why a category has no score; say so instead of a bare "n/a".
    let mut errors: Vec<&str> = audits
        .as_object()
        .unwrap_or(&empty)
        .values()
        .filter_map(|audit| audit["errorMessage"].as_str())
        .filter(|message| !message.starts_with("Required "))
        .collect();
    let errored = errors.len();
    errors.sort_unstable();
    errors.dedup();
    if errored > 0 {
        out.push_str(&format!("\n\n{errored} audits failed to run:"));
        for error in errors.iter().take(3) {
            out.push_str(&format!("\n- {error}"));
        }
    }
    let metrics: Vec<_> = METRICS
        .iter()
        .filter_map(|id| {
            let audit = &audits[id];
            Some(format!(
                "\n- {}: {}",
                audit["title"].as_str()?,
                audit["displayValue"].as_str()?
            ))
        })
        .collect();
    if !metrics.is_empty() {
        out.push_str("\n\nMetrics:");
        out.extend(metrics);
    }

    // Audits that Lighthouse scored as needing work, worst first.
    let mut failing: Vec<_> = audits
        .as_object()
        .unwrap_or(&empty)
        .iter()
        .filter(|(id, _)| !METRICS.contains(&id.as_str()))
        .filter_map(|(_, audit)| {
            let score = audit["score"].as_f64()?;
            let scored = matches!(
                audit["scoreDisplayMode"].as_str(),
                Some("binary" | "numeric" | "metricSavings")
            );
            (scored && score < 0.9).then_some((score, audit))
        })
        .collect();
    failing.sort_by(|a, b| a.0.total_cmp(&b.0));
    if !failing.is_empty() {
        out.push_str(&format!(
            "\n\nAudits needing work ({} of {} shown):",
            failing.len().min(MAX_OPPORTUNITIES),
            failing.len()
        ));
        for (_, audit) in failing.iter().take(MAX_OPPORTUNITIES) {
            out.push_str(&format!("\n- {}", audit["title"].as_str().unwrap_or("?")));
            if let Some(value) = audit["displayValue"].as_str().filter(|v| !v.is_empty()) {
                out.push_str(&format!(" ({value})"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn arguments_reflect_the_run() {
        let run = Run {
            url: "https://a.test/",
            port: 9222,
            form_factor: FormFactor::Desktop,
            categories: &[Category::Performance, Category::BestPractices],
            base: Path::new("/tmp/out/lh"),
            executable: None,
        };
        let args: Vec<_> = arguments(&run)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(args[0], "https://a.test/");
        for expected in [
            "--port=9222",
            "--output-path=/tmp/out/lh",
            "--preset=desktop",
            "--only-categories=performance,best-practices",
        ] {
            assert!(args.iter().any(|a| a == expected), "{expected} in {args:?}");
        }
    }

    #[test]
    fn summary_lists_scores_metrics_and_failing_audits() {
        let report = json!({
            "lighthouseVersion": "13.0.0",
            "finalDisplayedUrl": "https://a.test/",
            "configSettings": {"formFactor": "mobile"},
            "runWarnings": ["Page was redirected"],
            "categories": {"performance": {"title": "Performance", "score": 0.874}},
            "audits": {
                "largest-contentful-paint": {"title": "Largest Contentful Paint", "score": 0.4, "scoreDisplayMode": "numeric", "displayValue": "4.2 s"},
                "unused-javascript": {"title": "Reduce unused JavaScript", "score": 0.5, "scoreDisplayMode": "metricSavings", "displayValue": "Est savings of 120 KiB"},
                "render-blocking": {"title": "Render blocking requests", "score": 0.0, "scoreDisplayMode": "metricSavings"},
                "fine": {"title": "Fine", "score": 1.0, "scoreDisplayMode": "binary"},
                "info": {"title": "Informative", "score": 0.0, "scoreDisplayMode": "informative"},
            },
        });
        let summary = summarize(&report);
        assert!(summary.contains("Lighthouse 13.0.0 report for https://a.test/ (mobile)"));
        assert!(summary.contains("Warning: Page was redirected"));
        assert!(summary.contains("- Performance: 87"));
        assert!(summary.contains("- Largest Contentful Paint: 4.2 s"));
        let blocking = summary.find("- Render blocking requests").expect(&summary);
        let unused = summary
            .find("- Reduce unused JavaScript (Est savings of 120 KiB)")
            .expect(&summary);
        assert!(blocking < unused, "{summary}");
        assert!(!summary.contains("Fine") && !summary.contains("Informative"));
    }

    #[test]
    fn unscored_categories_fail_with_the_audit_errors() {
        let report = json!({
            "categories": {"performance": {"title": "Performance", "score": null}},
            "audits": {
                "a": {"title": "A", "score": null, "scoreDisplayMode": "error", "errorMessage": "Unable to determine tid"},
                "b": {"title": "B", "score": null, "scoreDisplayMode": "error", "errorMessage": "Unable to determine tid"},
            },
        });
        assert!(is_failed(&report));
        let summary = summarize(&report);
        assert!(summary.contains("- Performance: n/a"), "{summary}");
        assert!(
            summary.contains("2 audits failed to run:\n- Unable to determine tid"),
            "{summary}"
        );
        assert!(!is_failed(&json!({"categories": {"seo": {"score": 0.5}}})));
    }

    #[test]
    fn summary_surfaces_runtime_errors() {
        let report = json!({"runtimeError": {"message": "Unable to load the page"}});
        assert!(is_failed(&report));
        assert!(summarize(&report).contains("could not audit the page: Unable to load the page"));
    }
}
