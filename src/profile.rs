//! Recording JS CPU profiles (CDP `Profiler`) and Performance-panel traces (CDP `Tracing`) on a
//! page, and summarising them so an agent doesn't have to read the raw files.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use base64::Engine;
use chromiumoxide::{
    Page,
    cdp::{
        browser_protocol::{
            io::{CloseParams, ReadParams},
            page::{EventLoadEventFired, ReloadParams},
            tracing::{
                EndParams, EventTracingComplete, StartParams as TracingStartParams,
                StartTransferMode, StreamFormat, TraceConfig,
            },
        },
        js_protocol::profiler::{
            DisableParams, EnableParams, SetSamplingIntervalParams,
            StartParams as ProfilerStartParams, StopParams,
        },
    },
};
use futures::StreamExt;
use rmcp::schemars;
use serde_json::Value;

use crate::error::Error;

/// Sampling interval of the CPU profiler. DevTools' default of 1ms is too coarse for short runs.
const SAMPLING_INTERVAL_MICROS: i64 = 200;
/// How long Chrome gets to flush a trace after `Tracing.end`.
const TRACE_FLUSH_TIMEOUT: Duration = Duration::from_secs(60);
/// Main-thread tasks longer than this block input, per the Long Tasks spec.
const LONG_TASK_MICROS: f64 = 50_000.0;
const TOP_ROWS: usize = 15;

/// What the DevTools Performance panel records, minus its JS sampling profiler
/// (`disabled-by-default-v8.cpu_profiler`): that costs tens of milliseconds of main-thread time,
/// which skews a benchmark, and the `cpu` kind records the same data.
const TRACE_CATEGORIES: &[&str] = &[
    "-*",
    "devtools.timeline",
    "disabled-by-default-devtools.timeline",
    "disabled-by-default-devtools.timeline.frame",
    "disabled-by-default-devtools.screenshot",
    "v8.execute",
    "v8",
    "loading",
    "latencyInfo",
    "blink.user_timing",
    "blink.console",
];

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// JS CPU profile: which functions use CPU time
    Cpu,
    /// Performance trace: scripting, layout, paint and long tasks
    Trace,
    /// Record both at once
    Both,
}

impl Kind {
    fn cpu(self) -> bool {
        matches!(self, Kind::Cpu | Kind::Both)
    }

    fn trace(self) -> bool {
        matches!(self, Kind::Trace | Kind::Both)
    }
}

/// A recording in progress on a page.
#[derive(Debug)]
pub struct Recording {
    kind: Kind,
    started: Instant,
}

impl Recording {
    pub fn includes_trace(&self) -> bool {
        self.kind.trace()
    }
}

pub async fn start(page: &Page, kind: Kind) -> Result<Recording, Error> {
    if kind.trace() {
        let config = TRACE_CATEGORIES
            .iter()
            .fold(TraceConfig::builder(), |b, c| b.included_categorie(*c))
            .build();
        page.execute(
            TracingStartParams::builder()
                .transfer_mode(StartTransferMode::ReturnAsStream)
                .stream_format(StreamFormat::Json)
                .trace_config(config)
                .build(),
        )
        .await
        .map_err(|e| {
            anyhow!(
                "Failed to start tracing: {e}. Chrome records one trace at a time per browser, so \
                 stop any trace running on another page (or a Lighthouse run) first."
            )
        })?;
    }
    if kind.cpu()
        && let Err(e) = start_cpu(page).await
    {
        if kind.trace() {
            let _ = page.execute(EndParams::default()).await;
        }
        return Err(e);
    }
    Ok(Recording {
        kind,
        started: Instant::now(),
    })
}

/// Reload `page` and wait for its load event, so a recording covers the whole page load.
/// (`Page::reload` returns as soon as the reload is sent if the page had already loaded.)
pub async fn reload(page: &Page) -> Result<(), Error> {
    let mut loaded = page.event_listener::<EventLoadEventFired>().await?;
    page.execute(ReloadParams::default()).await?;
    loaded
        .next()
        .await
        .ok_or_else(|| anyhow!("The page went away while reloading"))?;
    Ok(())
}

async fn start_cpu(page: &Page) -> Result<(), Error> {
    page.execute(EnableParams::default()).await?;
    page.execute(SetSamplingIntervalParams::new(SAMPLING_INTERVAL_MICROS))
        .await?;
    page.execute(ProfilerStartParams::default()).await?;
    Ok(())
}

/// Stop `recording`, write its files next to `base` (which has no extension) and return a summary.
pub async fn stop(page: &Page, recording: Recording, base: &Path) -> Result<String, Error> {
    let mut sections = vec![format!(
        "Recorded {:.1}s.",
        recording.started.elapsed().as_secs_f64()
    )];
    let mut first_error = None;

    // The CPU profile is stopped first so flushing the trace doesn't show up in it.
    if recording.kind.cpu() {
        match stop_cpu(page, &with_suffix(base, ".cpuprofile")).await {
            Ok(section) => sections.push(section),
            Err(e) => first_error = Some(e),
        }
    }
    if recording.kind.trace() {
        match stop_trace(page, &with_suffix(base, ".trace.json")).await {
            Ok(section) => sections.push(section),
            Err(e) => first_error = first_error.or(Some(e)),
        }
    }

    match first_error {
        // Report what was saved even if the other half failed.
        Some(e) if sections.len() > 1 => {
            sections.push(format!("The other recording failed: {e}"));
            Ok(sections.join("\n\n"))
        }
        Some(e) => Err(e),
        None => Ok(sections.join("\n\n")),
    }
}

fn with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

async fn stop_cpu(page: &Page, path: &Path) -> Result<String, Error> {
    let stopped = page.execute(StopParams::default()).await;
    let _ = page.execute(DisableParams::default()).await;
    let profile = serde_json::to_value(&stopped?.result.profile)?;
    std::fs::write(path, serde_json::to_vec(&profile)?)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(format!(
        "## JS CPU profile\nSaved to {} (open in DevTools > Performance, or any .cpuprofile \
         viewer).\n{}",
        path.display(),
        summarize_cpu_profile(&profile)
    ))
}

async fn stop_trace(page: &Page, path: &Path) -> Result<String, Error> {
    let mut complete = page.event_listener::<EventTracingComplete>().await?;
    page.execute(EndParams::default()).await?;
    let event = tokio::time::timeout(TRACE_FLUSH_TIMEOUT, complete.next())
        .await
        .map_err(|_| Error::Timeout)?
        .ok_or_else(|| anyhow!("The page went away before the trace was delivered"))?;
    let handle = event
        .stream
        .clone()
        .ok_or_else(|| anyhow!("Chrome did not return a trace stream"))?;

    let mut bytes = Vec::new();
    let read = async {
        loop {
            let chunk = page
                .execute(
                    ReadParams::builder()
                        .handle(handle.clone())
                        .build()
                        .map_err(Error::FailedToBuildConfig)?,
                )
                .await?;
            if chunk.result.base64_encoded.unwrap_or(false) {
                bytes.extend(base64::engine::general_purpose::STANDARD.decode(&chunk.result.data)?);
            } else {
                bytes.extend_from_slice(chunk.result.data.as_bytes());
            }
            if chunk.result.eof {
                return Ok::<_, Error>(());
            }
        }
    }
    .await;
    let _ = page.execute(CloseParams::new(handle)).await;
    read?;

    std::fs::write(path, &bytes).with_context(|| format!("Failed to write {}", path.display()))?;

    // The page's main frame id is its target id; it picks this page's renderer out of the trace.
    let frame = page.target_id().inner().clone();
    let size_mb = bytes.len() as f64 / (1024.0 * 1024.0);
    let summary = tokio::task::spawn_blocking(move || summarize_trace(&bytes, &frame))
        .await
        .map_err(|e| anyhow!("Trace summary panicked: {e}"))?
        .unwrap_or_else(|e| format!("Could not summarise the trace: {e}"));
    let lost = if event.data_loss_occurred {
        "\nWarning: the trace buffer overflowed, so some events were dropped. Record a shorter \
         interval."
    } else {
        ""
    };
    Ok(format!(
        "## Performance trace\nSaved to {} ({size_mb:.1} MB; load it in DevTools > \
         Performance).{lost}\n{summary}",
        path.display()
    ))
}

/// Bundler and CDN urls can run to kilobytes; keep enough to identify the script.
fn short_url(url: &str) -> String {
    const MAX: usize = 80;
    let mut short = match url.split_once('?') {
        Some((path, _)) => format!("{path}?…"),
        None => url.to_owned(),
    };
    if short.chars().count() > MAX {
        let tail: String = short.chars().rev().take(MAX - 1).collect();
        short = format!("…{}", tail.chars().rev().collect::<String>());
    }
    short
}

fn ms(micros: f64) -> String {
    format!("{:.1} ms", micros / 1000.0)
}

fn table(rows: &[(String, f64)], total: f64) -> String {
    rows.iter()
        .map(|(label, micros)| {
            let share = if total > 0.0 {
                micros / total * 100.0
            } else {
                0.0
            };
            format!("{:>10}  {share:>5.1}%  {label}", ms(*micros))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Top functions by self time of a `Profiler.stop` profile.
pub fn summarize_cpu_profile(profile: &Value) -> String {
    let empty = Vec::new();
    let nodes = profile["nodes"].as_array().unwrap_or(&empty);
    let samples = profile["samples"].as_array().unwrap_or(&empty);
    let deltas = profile["timeDeltas"].as_array().unwrap_or(&empty);

    let labels: HashMap<i64, String> = nodes
        .iter()
        .filter_map(|node| {
            let frame = &node["callFrame"];
            let name = match frame["functionName"].as_str() {
                Some("") | None => "(anonymous)",
                Some(name) => name,
            };
            let label = match frame["url"].as_str() {
                Some(url) if !url.is_empty() => format!(
                    "{name}  {}:{}",
                    short_url(url),
                    frame["lineNumber"].as_i64().unwrap_or(0) + 1
                ),
                _ => name.to_owned(),
            };
            Some((node["id"].as_i64()?, label))
        })
        .collect();

    // timeDeltas[i] is the time since the previous sample, so sample i ran for timeDeltas[i + 1].
    let mut self_time: HashMap<&str, f64> = HashMap::new();
    for (i, sample) in samples.iter().enumerate() {
        let delta = deltas.get(i + 1).and_then(Value::as_f64).unwrap_or(0.0);
        if let Some(label) = sample.as_i64().and_then(|id| labels.get(&id)) {
            *self_time.entry(label).or_default() += delta.max(0.0);
        }
    }

    let mut idle = 0.0;
    let mut rows = Vec::new();
    for (label, micros) in self_time {
        match label {
            "(idle)" => idle += micros,
            "(root)" => {}
            _ => rows.push((label.to_owned(), micros)),
        }
    }
    let active: f64 = rows.iter().map(|(_, t)| t).sum();
    if rows.is_empty() {
        return "No CPU samples outside idle were recorded.".into();
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(TOP_ROWS);

    format!(
        "{} samples; CPU active {}, idle {}.\nTop functions by self time (share of active \
         time):\n{}",
        samples.len(),
        ms(active),
        ms(idle),
        table(&rows, active)
    )
}

#[derive(Debug, serde::Deserialize)]
struct TraceFile {
    #[serde(rename = "traceEvents")]
    events: Vec<TraceEvent>,
}

#[derive(Debug, serde::Deserialize)]
struct TraceEvent {
    #[serde(default)]
    name: String,
    #[serde(default)]
    ph: String,
    #[serde(default)]
    ts: f64,
    dur: Option<f64>,
    #[serde(default)]
    pid: i64,
    #[serde(default)]
    tid: i64,
    #[serde(default)]
    args: Value,
}

fn trace_category(name: &str) -> &'static str {
    match name {
        "EvaluateScript"
        | "FunctionCall"
        | "TimerFire"
        | "EventDispatch"
        | "FireAnimationFrame"
        | "FireIdleCallback"
        | "RunMicrotasks"
        | "XHRReadyStateChange"
        | "XHRLoad"
        | "ProfileCall"
        | "v8.compile"
        | "v8.compileModule"
        | "v8.evaluateModule"
        | "v8.run"
        | "v8.produceCache"
        | "v8.callFunction"
        | "V8.DeoptimizeCode"
        | "MajorGC"
        | "MinorGC"
        | "CppGC.IncrementalSweep"
        | "BlinkGC.AtomicPhase" => "Scripting",
        "UpdateLayoutTree"
        | "RecalculateStyles"
        | "Layout"
        | "HitTest"
        | "ScrollLayer"
        | "UpdateLayerTree"
        | "PrePaint"
        | "IntersectionObserverController::computeIntersections" => "Style & layout",
        "Paint"
        | "PaintImage"
        | "Layerize"
        | "Commit"
        | "CompositeLayers"
        | "UpdateLayer"
        | "RasterTask"
        | "Decode Image"
        | "Draw LazyPixelRef"
        | "ImageDecodeTask"
        | "Decode LazyPixelRef" => "Paint & composite",
        "ParseHTML"
        | "ParseAuthorStyleSheet"
        | "ResourceReceivedData"
        | "ResourceFinish"
        | "ResourceReceiveResponse"
        | "ResourceSendRequest" => "Loading & parsing",
        name if name.starts_with("V8.GC") || name.starts_with("v8.") || name.starts_with("V8.") => {
            "Scripting"
        }
        _ => "Other",
    }
}

/// Main-thread time by category, the costliest event types and the long tasks of a trace.
/// `frame` is the main frame id of the page being measured.
pub fn summarize_trace(trace: &[u8], frame: &str) -> anyhow::Result<String> {
    let events = match serde_json::from_slice::<TraceFile>(trace) {
        Ok(file) => file.events,
        // Older Chrome versions emit a bare array.
        Err(_) => serde_json::from_slice::<Vec<TraceEvent>>(trace)?,
    };

    let mut main_threads = HashSet::new();
    let mut page_pids = HashSet::new();
    for event in &events {
        match event.name.as_str() {
            "thread_name" if event.args["name"] == "CrRendererMain" => {
                main_threads.insert((event.pid, event.tid));
            }
            "TracingStartedInBrowser" => {
                for f in event.args["data"]["frames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if f["frame"] == frame
                        && let Some(pid) = f["processId"].as_i64()
                    {
                        page_pids.insert(pid);
                    }
                }
            }
            "FrameCommittedInBrowser" | "ProcessReadyInBrowser" => {
                let data = &event.args["data"];
                if data["frame"] == frame
                    && let Some(pid) = data["processId"].as_i64()
                {
                    page_pids.insert(pid);
                }
            }
            _ => {}
        }
    }
    let scoped = main_threads.iter().any(|(pid, _)| page_pids.contains(pid));

    let mut by_thread: HashMap<(i64, i64), Vec<&TraceEvent>> = HashMap::new();
    for event in &events {
        let thread = (event.pid, event.tid);
        if event.ph == "X"
            && event.dur.is_some()
            && main_threads.contains(&thread)
            && (!scoped || page_pids.contains(&event.pid))
        {
            by_thread.entry(thread).or_default().push(event);
        }
    }
    if by_thread.is_empty() {
        return Ok("The trace has no renderer main-thread events.".into());
    }

    let mut by_category: HashMap<&str, f64> = HashMap::new();
    let mut by_name: HashMap<&str, f64> = HashMap::new();
    let mut long_tasks: Vec<f64> = Vec::new();
    let (mut first, mut last) = (f64::MAX, f64::MIN);

    for thread in by_thread.values_mut() {
        // Parents before children: earlier start first, and the longer event first on a tie.
        thread.sort_by(|a, b| {
            a.ts.total_cmp(&b.ts)
                .then(b.dur.unwrap_or(0.0).total_cmp(&a.dur.unwrap_or(0.0)))
        });
        // Open events as (end, name, self time so far).
        let mut stack: Vec<(f64, &str, f64)> = Vec::new();
        let close = |(_, name, self_time): (f64, &'_ str, f64),
                     by_category: &mut HashMap<&str, f64>| {
            // A task's own time is the browser's bookkeeping, not page work.
            if name != "RunTask" {
                *by_category.entry(trace_category(name)).or_default() += self_time;
            }
        };
        for event in thread.iter() {
            let dur = event.dur.unwrap_or(0.0);
            let end = event.ts + dur;
            first = first.min(event.ts);
            last = last.max(end);
            while stack.last().is_some_and(|open| open.0 <= event.ts) {
                let closed = stack.pop().expect("stack is not empty");
                *by_name.entry(closed.1).or_default() += closed.2;
                close(closed, &mut by_category);
            }
            if let Some(parent) = stack.last_mut() {
                parent.2 -= dur.min(parent.0 - event.ts);
            }
            if event.name == "RunTask" && dur > LONG_TASK_MICROS {
                long_tasks.push(dur);
            }
            stack.push((end, event.name.as_str(), dur));
        }
        for closed in stack.drain(..).rev() {
            *by_name.entry(closed.1).or_default() += closed.2;
            close(closed, &mut by_category);
        }
    }
    by_name.remove("RunTask");

    let sorted = |map: HashMap<&str, f64>| {
        let mut rows: Vec<_> = map
            .into_iter()
            .filter(|(_, t)| *t >= 50.0)
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(TOP_ROWS);
        rows
    };
    let busy: f64 = by_category.values().sum();
    if busy < 50.0 {
        return Ok(format!(
            "The page's main thread did no measurable work in the {} recorded.",
            ms((last - first).max(0.0))
        ));
    }
    let blocking: f64 = long_tasks.iter().map(|d| d - LONG_TASK_MICROS).sum();
    let longest = long_tasks.iter().copied().fold(0.0, f64::max);

    let mut out = format!(
        "Main thread busy for {} of {}{}.\nLong tasks (> 50 ms): {}",
        ms(busy),
        ms(last - first),
        if scoped {
            ""
        } else {
            " (all renderers: this page's process could not be identified)"
        },
        long_tasks.len()
    );
    if !long_tasks.is_empty() {
        out.push_str(&format!(
            ", longest {}, total blocking time {}",
            ms(longest),
            ms(blocking)
        ));
    }
    out.push_str(&format!(
        "\nMain-thread time by category:\n{}\nCostliest event types by self time:\n{}",
        table(&sorted(by_category), busy),
        table(&sorted(by_name), busy)
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn cpu_profile_ranks_functions_by_self_time() {
        let frame = |name: &str, url: &str, line: i64| json!({"functionName": name, "url": url, "lineNumber": line});
        let profile = json!({
            "nodes": [
                {"id": 1, "callFrame": frame("(root)", "", -1)},
                {"id": 2, "callFrame": frame("(idle)", "", -1)},
                {"id": 3, "callFrame": frame("hot", "https://a.test/app.js", 9)},
                {"id": 4, "callFrame": frame("", "https://a.test/app.js", 0)},
            ],
            "samples": [3, 3, 4, 2, 3],
            "timeDeltas": [0, 1000, 3000, 500, 8000],
        });
        let summary = summarize_cpu_profile(&profile);
        // hot: 1000 + 3000 + (last sample) 0 = 4 ms; anonymous: 0.5 ms; idle: 8 ms.
        assert!(
            summary.contains("CPU active 4.5 ms, idle 8.0 ms"),
            "{summary}"
        );
        let hot = summary
            .find("hot  https://a.test/app.js:10")
            .expect(&summary);
        let anon = summary
            .find("(anonymous)  https://a.test/app.js:1")
            .expect(&summary);
        assert!(hot < anon, "{summary}");
        assert!(summary.contains("88.9%"), "{summary}");
    }

    #[test]
    fn long_urls_are_shortened() {
        assert_eq!(short_url("https://a.test/app.js"), "https://a.test/app.js");
        assert_eq!(
            short_url("https://a.test/load.php?modules=a%2Cb"),
            "https://a.test/load.php?…"
        );
        let long = format!("https://a.test/{}/app.js", "x".repeat(200));
        let short = short_url(&long);
        assert_eq!(short.chars().count(), 80);
        assert!(
            short.starts_with('…') && short.ends_with("/app.js"),
            "{short}"
        );
    }

    #[test]
    fn idle_trace_is_reported() {
        let trace = json!([
            {"name": "thread_name", "ph": "M", "pid": 10, "tid": 1, "args": {"name": "CrRendererMain"}},
            {"name": "RunTask", "ph": "X", "pid": 10, "tid": 1, "ts": 0, "dur": 20},
        ]);
        let summary = summarize_trace(trace.to_string().as_bytes(), "nope").unwrap();
        assert!(summary.contains("no measurable work"), "{summary}");
    }

    #[test]
    fn empty_cpu_profile_is_reported() {
        assert!(summarize_cpu_profile(&json!({"nodes": []})).contains("No CPU samples"));
    }

    #[test]
    fn trace_uses_self_time_of_this_pages_main_thread() {
        let x = |name: &str, pid: i64, ts: f64, dur: f64| json!({"name": name, "ph": "X", "pid": pid, "tid": 1, "ts": ts, "dur": dur});
        let main = |pid: i64| json!({"name": "thread_name", "ph": "M", "pid": pid, "tid": 1, "args": {"name": "CrRendererMain"}});
        let trace = json!({"traceEvents": [
            main(10),
            main(20),
            {"name": "TracingStartedInBrowser", "ph": "I", "pid": 1, "tid": 1, "ts": 0,
             "args": {"data": {"frames": [{"frame": "F1", "processId": 10}, {"frame": "F2", "processId": 20}]}}},
            x("RunTask", 10, 0.0, 120_000.0),
            x("FunctionCall", 10, 10_000.0, 100_000.0),
            x("Layout", 10, 20_000.0, 30_000.0),
            x("RunTask", 10, 200_000.0, 10_000.0),
            x("Paint", 10, 201_000.0, 5_000.0),
            // Another page's renderer must not be counted.
            x("RunTask", 20, 0.0, 900_000.0),
            x("FunctionCall", 20, 0.0, 900_000.0),
        ]});
        let summary = summarize_trace(trace.to_string().as_bytes(), "F1").unwrap();
        assert!(
            summary.contains("Main thread busy for 105.0 ms of 210.0 ms."),
            "{summary}"
        );
        assert!(
            summary
                .contains("Long tasks (> 50 ms): 1, longest 120.0 ms, total blocking time 70.0 ms"),
            "{summary}"
        );
        assert!(summary.contains("70.0 ms   66.7%  Scripting"), "{summary}");
        assert!(
            summary.contains("30.0 ms   28.6%  Style & layout"),
            "{summary}"
        );
        assert!(
            summary.contains("5.0 ms    4.8%  Paint & composite"),
            "{summary}"
        );
        assert!(summary.contains("FunctionCall"), "{summary}");
    }

    #[test]
    fn trace_without_frame_match_falls_back_to_all_renderers() {
        let trace = json!([
            {"name": "thread_name", "ph": "M", "pid": 10, "tid": 1, "args": {"name": "CrRendererMain"}},
            {"name": "Layout", "ph": "X", "pid": 10, "tid": 1, "ts": 0, "dur": 2000},
        ]);
        let summary = summarize_trace(trace.to_string().as_bytes(), "nope").unwrap();
        assert!(summary.contains("all renderers"), "{summary}");
        assert!(summary.contains("Style & layout"), "{summary}");
    }
}
