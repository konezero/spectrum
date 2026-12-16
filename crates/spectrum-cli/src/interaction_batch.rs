//! `interaction_batch`: a short ordered list of existing input actions inside one
//! active interaction, followed by one optional masked attached-window image.
//!
//! This module owns only argument validation, the sequential run loop, the
//! batch result shape and the session-memory `batch_id` ledger. It does not
//! send input or capture pixels itself: the MCP adapter hands it one task per
//! step, each built by the same code path as the individual input tool, and a
//! final-image closure that uses the masked attached-window `image` path.

use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub(crate) const TOOL: &str = "interaction_batch";
/// Most steps one batch may carry.
pub(crate) const MAX_STEPS: usize = 32;
/// Most `wait_ms` one step may request.
pub(crate) const MAX_STEP_WAIT_MS: u64 = 5_000;
/// Most `wait_ms` all steps together may request.
pub(crate) const MAX_TOTAL_WAIT_MS: u64 = 15_000;
/// Wall-clock budget for the step loop; a step does not start after it.
pub(crate) const MAX_BATCH_DURATION: Duration = Duration::from_secs(60);
const MAX_BATCH_ID_CHARS: usize = 128;
/// Completed batches remembered for `batch_id` replay in this server process.
const LEDGER_CAPACITY: usize = 32;
const WAIT_SLICE: Duration = Duration::from_millis(10);
/// `wait: "settle"`: how long the surface must stay unchanged after it changed.
const SETTLE_QUIET: Duration = Duration::from_millis(250);
/// `wait: "settle"`: how long to wait for a first change before going on without one.
const SETTLE_NO_CHANGE: Duration = Duration::from_millis(400);
/// `wait: "settle"`: the longest wait when the step gives no `wait_ms`.
const SETTLE_DEFAULT_CAP_MS: u64 = 3_000;
const SETTLE_SLICE: Duration = Duration::from_millis(30);

/// What a settling step watches. The adapter implements it on the capture session.
pub(crate) trait Watch {
    /// Called before the step is sent: changes are counted from here.
    fn mark(&mut self);
    /// Whether the surface changed since the mark and how long it has been unchanged,
    /// or `None` when that cannot be told right now.
    fn sample(&mut self) -> Option<(bool, Duration)>;
}

#[cfg(test)]
struct Unwatched;

#[cfg(test)]
impl Watch for Unwatched {
    fn mark(&mut self) {}
    fn sample(&mut self) -> Option<(bool, Duration)> {
        None
    }
}

/// Individual input tools a step may name. `focus` and interaction lifecycle
/// tools are deliberately excluded.
pub(crate) const STEP_TOOLS: [&str; 6] = ["click", "hover", "scroll", "drag", "key", "type"];
/// Input tools aimed at a point, which an `observed_frame` guard can protect.
pub(crate) const POINTER_TOOLS: [&str; 4] = ["click", "drag", "hover", "scroll"];
const BATCH_ARGS: [&str; 8] = [
    "batch_id",
    "observed_frame",
    "interaction",
    "generation",
    "steps",
    "image",
    "region",
    "target_session",
];
/// Step keys owned by the batch and copied into every step.
const BATCH_OWNED_STEP_ARGS: [&str; 4] = [
    "interaction",
    "generation",
    "target_session",
    "observed_frame",
];

#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub tool: &'static str,
    /// Arguments for the individual tool, with the batch's interaction and
    /// generation filled in and `tool`/`wait_ms` removed.
    pub arguments: Value,
    /// A fixed pause after the step, or with `settle` the longest the wait may take.
    pub wait_ms: u64,
    pub settle: bool,
    /// With `settle`: a change is expected, so an unchanged surface is waited on until the cap.
    pub await_change: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub batch_id: String,
    pub interaction: u64,
    pub steps: Vec<Step>,
    pub image: bool,
    /// Raw `region` argument for the final image; the adapter parses it.
    pub region: Value,
    /// Order-insensitive digest of the whole argument object.
    pub digest: u64,
}

pub(crate) fn parse(args: &Value) -> Result<Plan, String> {
    let object = args
        .as_object()
        .ok_or("invalid_argument: interaction_batch arguments must be an object")?;
    if let Some(key) = object
        .keys()
        .find(|key| !BATCH_ARGS.contains(&key.as_str()))
    {
        return Err(format!("invalid_argument: unknown argument {key}"));
    }
    let batch_id = args["batch_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.chars().count() <= MAX_BATCH_ID_CHARS)
        .ok_or("invalid_argument: batch_id must be 1 to 128 characters, not only whitespace")?
        .to_owned();
    let interaction = args["interaction"]
        .as_u64()
        .filter(|id| *id >= 1)
        .ok_or("invalid_argument: interaction must be an id")?;
    let generation = args["generation"]
        .as_u64()
        .filter(|generation| *generation >= 1)
        .ok_or("invalid_argument: generation is required")?;
    let observed_frame = match &args["observed_frame"] {
        Value::Null => None,
        value => Some(
            value
                .as_u64()
                .filter(|frame| *frame >= 1)
                .ok_or("invalid_argument: observed_frame must be a frame id")?,
        ),
    };
    let raw_steps = args["steps"]
        .as_array()
        .filter(|steps| !steps.is_empty())
        .ok_or("invalid_argument: steps must be a non-empty array")?;
    if raw_steps.len() > MAX_STEPS {
        return Err(format!(
            "quota_exceeded: a batch may have at most {MAX_STEPS} steps"
        ));
    }
    let mut steps = Vec::with_capacity(raw_steps.len());
    let mut total_wait = 0u64;
    for (index, raw) in raw_steps.iter().enumerate() {
        let step = raw
            .as_object()
            .ok_or_else(|| format!("invalid_argument: steps[{index}] must be an object"))?;
        let tool = step
            .get("tool")
            .and_then(Value::as_str)
            .and_then(|name| STEP_TOOLS.iter().copied().find(|tool| *tool == name))
            .ok_or_else(|| {
                format!(
                    "invalid_argument: steps[{index}].tool must be one of {}",
                    STEP_TOOLS.join(", ")
                )
            })?;
        if let Some(key) = BATCH_OWNED_STEP_ARGS
            .iter()
            .find(|key| step.contains_key(**key))
        {
            return Err(format!(
                "invalid_argument: steps[{index}] must not set {key}; the batch sets it"
            ));
        }
        let wait_ms = match step.get("wait_ms") {
            None | Some(Value::Null) => 0,
            Some(value) => value
                .as_u64()
                .filter(|ms| *ms <= MAX_STEP_WAIT_MS)
                .ok_or_else(|| {
                    format!(
                        "invalid_argument: steps[{index}].wait_ms must be 0 to {MAX_STEP_WAIT_MS}"
                    )
                })?,
        };
        let (settle, await_change) = match step.get("wait") {
            None | Some(Value::Null) => (false, false),
            Some(Value::String(wait)) if wait == "settle" => (true, false),
            Some(Value::String(wait)) if wait == "change" => (true, true),
            Some(_) => {
                return Err(format!(
                    "invalid_argument: steps[{index}].wait must be \"settle\" or \"change\"; for a fixed pause use wait_ms"
                ));
            }
        };
        // A settling wait usually ends early; the batch deadline bounds it.
        if !settle {
            total_wait += wait_ms;
        }
        let wait_ms = if settle && wait_ms == 0 {
            SETTLE_DEFAULT_CAP_MS
        } else {
            wait_ms
        };
        let guarded = match step.get("guard") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(guard)) => *guard,
            Some(_) => {
                return Err(format!(
                    "invalid_argument: steps[{index}].guard must be a boolean"
                ));
            }
        };
        let mut arguments = serde_json::Map::new();
        for (key, value) in step {
            if !matches!(key.as_str(), "tool" | "wait" | "wait_ms" | "guard") {
                arguments.insert(key.clone(), value.clone());
            }
        }
        // The batch's guard applies to pointer steps unless a step opts out;
        // the adapter refuses a guard_region left without observed_frame.
        if let Some(frame) = observed_frame
            && guarded
            && POINTER_TOOLS.contains(&tool)
        {
            arguments.insert("observed_frame".into(), json!(frame));
        }
        arguments.insert("interaction".into(), json!(interaction));
        arguments.insert("generation".into(), json!(generation));
        if !args["target_session"].is_null() {
            arguments.insert("target_session".into(), args["target_session"].clone());
        }
        steps.push(Step {
            tool,
            arguments: Value::Object(arguments),
            wait_ms,
            settle,
            await_change,
        });
    }
    if total_wait > MAX_TOTAL_WAIT_MS {
        return Err(format!(
            "quota_exceeded: steps may wait at most {MAX_TOTAL_WAIT_MS} ms in total"
        ));
    }
    let image = match &args["image"] {
        Value::Null => true,
        Value::Bool(image) => *image,
        _ => return Err("invalid_argument: image must be a boolean".into()),
    };
    let region = args["region"].clone();
    if !image && !region.is_null() {
        return Err("invalid_argument: region applies only to the final image".into());
    }
    Ok(Plan {
        batch_id,
        interaction,
        steps,
        image,
        region,
        digest: digest(args),
    })
}

/// Digest of a JSON value that ignores object key order.
pub(crate) fn digest(value: &Value) -> u64 {
    fn feed(value: &Value, hasher: &mut DefaultHasher) {
        match value {
            Value::Null => 0u8.hash(hasher),
            Value::Bool(b) => (1u8, b).hash(hasher),
            Value::Number(n) => (2u8, n.to_string()).hash(hasher),
            Value::String(s) => (3u8, s).hash(hasher),
            Value::Array(items) => {
                (4u8, items.len()).hash(hasher);
                for item in items {
                    feed(item, hasher);
                }
            }
            Value::Object(map) => {
                (5u8, map.len()).hash(hasher);
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                for key in keys {
                    key.hash(hasher);
                    feed(&map[key], hasher);
                }
            }
        }
    }
    let mut hasher = DefaultHasher::new();
    feed(value, &mut hasher);
    hasher.finish()
}

/// Session-memory record of finished batches, keyed by `batch_id`. Only the
/// payload digest and the text summary are kept: no typed text, no pixels.
#[derive(Default)]
pub(crate) struct Ledger {
    entries: VecDeque<(String, u64, Value)>,
}

pub(crate) enum Lookup {
    /// Never seen (or already evicted): run it.
    Fresh,
    /// Same id and payload finished before: return this instead of re-sending.
    Replay(Value),
}

impl Ledger {
    pub(crate) fn lookup(&self, batch_id: &str, digest: u64) -> Result<Lookup, String> {
        match self.entries.iter().find(|(id, _, _)| id == batch_id) {
            None => Ok(Lookup::Fresh),
            Some((_, seen, summary)) if *seen == digest => Ok(Lookup::Replay(summary.clone())),
            Some(_) => Err(
                "invalid_argument: batch_id was already used with a different payload; use a new batch_id"
                    .into(),
            ),
        }
    }

    pub(crate) fn record(&mut self, batch_id: String, digest: u64, summary: Value) {
        self.entries.retain(|(id, _, _)| *id != batch_id);
        self.entries.push_back((batch_id, digest, summary));
        while self.entries.len() > LEDGER_CAPACITY {
            self.entries.pop_front();
        }
    }
}

/// Content returned for a replayed batch: the recorded summary only.
pub(crate) fn replay_content(mut summary: Value) -> Vec<Value> {
    summary["replayed"] = json!(true);
    if summary["image"]["status"] == "included" {
        summary["image"] = json!({
            "status": "not_replayed",
            "note": "a replay does not re-capture; call image for a current view"
        });
    }
    vec![json!({"type":"text","text":summary.to_string()})]
}

pub(crate) type StepTask = Box<dyn FnOnce() -> Result<Vec<Value>, String> + Send>;

pub(crate) struct RunResult {
    /// Text summary recorded in the ledger.
    pub summary: Value,
    /// MCP content: summary text, then the final image content if any.
    pub content: Vec<Value>,
}

#[cfg(test)]
pub(crate) fn run(
    plan: &Plan,
    tasks: Vec<StepTask>,
    stop: &dyn Fn() -> Option<String>,
    final_image: impl FnOnce() -> Result<Vec<Value>, String>,
) -> RunResult {
    run_watched(plan, tasks, stop, &mut Unwatched, final_image)
}

/// Run the steps in order. `stop` is polled before each step and during each
/// wait; a `Some(reason)` ends the batch before the next step. The first step
/// that is not delivered as `sent` ends the batch too. Nothing is retried.
/// The final image is taken only when no stop reason is pending.
pub(crate) fn run_watched(
    plan: &Plan,
    tasks: Vec<StepTask>,
    stop: &dyn Fn() -> Option<String>,
    watch: &mut dyn Watch,
    final_image: impl FnOnce() -> Result<Vec<Value>, String>,
) -> RunResult {
    run_inner(
        plan,
        tasks,
        stop,
        watch,
        final_image,
        Instant::now() + MAX_BATCH_DURATION,
    )
}

#[cfg(test)]
fn run_with_deadline(
    plan: &Plan,
    tasks: Vec<StepTask>,
    stop: &dyn Fn() -> Option<String>,
    final_image: impl FnOnce() -> Result<Vec<Value>, String>,
    deadline: Instant,
) -> RunResult {
    run_inner(plan, tasks, stop, &mut Unwatched, final_image, deadline)
}

fn run_inner(
    plan: &Plan,
    tasks: Vec<StepTask>,
    stop: &dyn Fn() -> Option<String>,
    watch: &mut dyn Watch,
    final_image: impl FnOnce() -> Result<Vec<Value>, String>,
    deadline: Instant,
) -> RunResult {
    let total = plan.steps.len();
    let mut receipts = Vec::new();
    let mut failure = None;
    let mut stopped = None;
    for (index, (step, task)) in plan.steps.iter().zip(tasks).enumerate() {
        if let Some(reason) = stop() {
            stopped = Some(json!({"before_step":index,"reason":reason}));
            break;
        }
        if Instant::now() >= deadline {
            stopped = Some(json!({
                "before_step": index,
                "reason": format!("timeout: the batch exceeded {} s before this step", MAX_BATCH_DURATION.as_secs())
            }));
            break;
        }
        if step.settle {
            watch.mark();
        }
        match task() {
            Ok(content) => {
                let receipt = content_receipt(&content);
                let delivery = receipt["delivery"].as_str().unwrap_or("sent").to_owned();
                let differs = receipt["text_check"] == "differs";
                receipts.push(
                    json!({"step":index,"tool":step.tool,"delivery":delivery,"receipt":receipt}),
                );
                // Later steps (a Ctrl+S, say) assume the text is there.
                if differs {
                    stopped = Some(json!({
                        "after_step": index,
                        "reason": "the text was sent but the focused field does not show it; look before continuing"
                    }));
                    break;
                }
            }
            Err(error) => {
                failure = Some(match serde_json::from_str::<Value>(&error) {
                    Ok(receipt) if receipt.get("delivery").is_some() => json!({
                        "step": index,
                        "tool": step.tool,
                        "delivery": receipt["delivery"].clone(),
                        "receipt": receipt,
                    }),
                    _ => json!({"step":index,"tool":step.tool,"delivery":"not_sent","error":error}),
                });
                break;
            }
        }
        let cap = Duration::from_millis(step.wait_ms);
        let interrupted = if step.settle {
            let cap = cap.min(deadline.saturating_duration_since(Instant::now()));
            let no_change_after = if step.await_change {
                cap
            } else {
                SETTLE_NO_CHANGE
            };
            match settle(watch, cap, no_change_after, stop) {
                Ok(outcome) => {
                    if let Some(receipt) = receipts.last_mut() {
                        receipt["settle"] = outcome;
                    }
                    None
                }
                Err(reason) => Some(reason),
            }
        } else if step.wait_ms > 0 {
            wait(cap, stop)
        } else {
            None
        };
        if let Some(reason) = interrupted {
            stopped = Some(json!({"after_step":index,"reason":reason}));
            break;
        }
    }
    let sent = receipts.len();
    // A step that was sent but stopped the batch is counted in `sent`.
    let attempted = sent + usize::from(failure.is_some());
    let status = if failure.is_some() {
        "failed"
    } else if stopped.is_some() {
        "stopped"
    } else {
        "completed"
    };
    let mut images = Vec::new();
    let image = if !plan.image {
        json!({"status":"not_requested"})
    } else if let Some(reason) = stop() {
        json!({"status":"skipped","reason":reason})
    } else {
        match final_image() {
            Ok(content) => {
                let metadata = content_receipt(&content);
                images = content;
                json!({"status":"included","metadata":metadata})
            }
            Err(error) => json!({"status":"failed","error":error}),
        }
    };
    let mut summary = json!({
        "batch_id": plan.batch_id,
        "interaction": plan.interaction,
        "status": status,
        "steps_total": total,
        "steps_sent": sent,
        "steps_not_run": total - attempted,
        "receipts": receipts,
        "image": image,
        "note": "delivery is not proof of a UI result; check the final image",
    });
    if let Some(failure) = failure {
        summary["failed_step"] = failure;
    }
    if let Some(stopped) = stopped {
        summary["stopped"] = stopped;
    }
    // The image content's own metadata text is folded into `image.metadata`.
    let mut content = vec![json!({"type":"text","text":summary.to_string()})];
    content.extend(images.into_iter().filter(|item| item["type"] != "text"));
    RunResult { summary, content }
}

fn content_receipt(content: &[Value]) -> Value {
    content
        .iter()
        .find(|item| item["type"] == "text")
        .and_then(|item| item["text"].as_str())
        .map(|text| serde_json::from_str(text).unwrap_or_else(|_| json!(text)))
        .unwrap_or(Value::Null)
}

/// Waits until the surface has changed and gone quiet, or has not changed at all for
/// a moment, or `cap` has passed. `Err` is a stop reason that arrived meanwhile.
fn settle(
    watch: &mut dyn Watch,
    cap: Duration,
    no_change_after: Duration,
    stop: &dyn Fn() -> Option<String>,
) -> Result<Value, String> {
    let started = Instant::now();
    loop {
        if let Some(reason) = stop() {
            return Err(reason);
        }
        let waited = started.elapsed();
        let outcome = match watch.sample() {
            Some((true, quiet)) if quiet >= SETTLE_QUIET => Some("settled"),
            Some((false, _)) if waited >= no_change_after => Some("no_change"),
            _ if waited >= cap => Some("timeout"),
            _ => None,
        };
        if let Some(outcome) = outcome {
            return Ok(json!({"outcome":outcome,"waited_ms":waited.as_millis()}));
        }
        std::thread::sleep(SETTLE_SLICE.min(cap.saturating_sub(waited)));
    }
}

fn wait(duration: Duration, stop: &dyn Fn() -> Option<String>) -> Option<String> {
    let until = Instant::now() + duration;
    loop {
        if let Some(reason) = stop() {
            return Some(reason);
        }
        let now = Instant::now();
        if now >= until {
            return None;
        }
        std::thread::sleep(WAIT_SLICE.min(until - now));
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    /// Reports the scripted answer for however long the wait has run.
    struct Scripted<F: Fn(Duration) -> Option<(bool, Duration)>> {
        marked: Option<Instant>,
        answer: F,
    }

    impl<F: Fn(Duration) -> Option<(bool, Duration)>> Watch for Scripted<F> {
        fn mark(&mut self) {
            self.marked = Some(Instant::now());
        }
        fn sample(&mut self) -> Option<(bool, Duration)> {
            (self.answer)(self.marked.expect("marked before the step").elapsed())
        }
    }

    fn outcome(cap_ms: u64, answer: impl Fn(Duration) -> Option<(bool, Duration)>) -> Value {
        outcome_of("settle", cap_ms, answer)
    }

    fn outcome_of(
        wait: &str,
        cap_ms: u64,
        answer: impl Fn(Duration) -> Option<(bool, Duration)>,
    ) -> Value {
        let plan = parse(&json!({
            "batch_id":"s","interaction":1,"generation":1,"image":false,
            "steps":[{"tool":"key","key":"Enter","wait":wait,"wait_ms":cap_ms}]
        }))
        .unwrap();
        let task: StepTask =
            Box::new(|| Ok(vec![json!({"type":"text","text":r#"{"delivery":"sent"}"#})]));
        let mut watch = Scripted {
            marked: None,
            answer,
        };
        let summary = run_watched(&plan, vec![task], &|| None, &mut watch, || unreachable!());
        assert_eq!(summary.summary["status"], "completed");
        summary.summary["receipts"][0]["settle"].clone()
    }

    #[test]
    fn goes_on_once_a_change_has_been_quiet() {
        let settle = outcome(5_000, |t| {
            Some((true, t.saturating_sub(Duration::from_millis(100))))
        });
        assert_eq!(settle["outcome"], "settled");
        let waited = settle["waited_ms"].as_u64().unwrap();
        assert!((300..2_000).contains(&waited), "{waited}");
    }

    #[test]
    fn goes_on_when_nothing_changes() {
        let settle = outcome(5_000, |t| Some((false, t)));
        assert_eq!(settle["outcome"], "no_change");
        assert!(settle["waited_ms"].as_u64().unwrap() >= 400);
    }

    #[test]
    fn change_waits_past_the_no_change_grace_for_a_late_paint() {
        let paint = Duration::from_millis(900);
        let settle = outcome_of("change", 5_000, move |t| {
            Some(match t.checked_sub(paint) {
                Some(since) => (true, since),
                None => (false, t),
            })
        });
        assert_eq!(settle["outcome"], "settled");
        assert!(settle["waited_ms"].as_u64().unwrap() >= 1_100);
    }

    #[test]
    fn change_that_never_comes_ends_at_the_cap() {
        let settle = outcome_of("change", 700, |t| Some((false, t)));
        assert_eq!(settle["outcome"], "no_change");
        assert!(settle["waited_ms"].as_u64().unwrap() >= 700);
    }

    #[test]
    fn a_surface_that_keeps_changing_ends_at_the_cap() {
        let settle = outcome(300, |_| Some((true, Duration::ZERO)));
        assert_eq!(settle["outcome"], "timeout");
    }

    #[test]
    fn no_answer_from_capture_ends_at_the_cap() {
        let settle = outcome(300, |_| None);
        assert_eq!(settle["outcome"], "timeout");
    }

    #[test]
    fn settle_has_a_default_cap_outside_the_fixed_wait_quota() {
        let steps = vec![json!({"tool":"key","key":"Enter","wait":"settle"}); 8];
        let plan =
            parse(&json!({"batch_id":"s","interaction":1,"generation":1,"steps":steps})).unwrap();
        assert!(plan.steps.iter().all(|s| s.settle && s.wait_ms == 3_000));
        let error = parse(&json!({"batch_id":"s","interaction":1,"generation":1,
            "steps":[{"tool":"key","key":"Enter","wait":"forever"}]}))
        .unwrap_err();
        assert!(error.contains("must be \"settle\" or"), "{error}");
    }
}

#[cfg(test)]
mod text_check_tests {
    use super::*;

    #[test]
    fn a_type_step_whose_text_does_not_show_stops_the_batch() {
        for (check, sent, status) in [("differs", 1, "stopped"), ("matches", 2, "completed")] {
            let step = |tool: &'static str| Step {
                tool,
                wait_ms: 0,
                settle: false,
                await_change: false,
                arguments: json!({}),
            };
            let plan = Plan {
                batch_id: "b".into(),
                interaction: 1,
                image: false,
                region: Value::Null,
                digest: 0,
                steps: vec![step("type"), step("key")],
            };
            let task = |receipt: Value| -> StepTask {
                Box::new(move || Ok(vec![json!({"type":"text","text":receipt.to_string()})]))
            };
            let tasks = vec![
                task(json!({"delivery":"sent","text_check":check})),
                task(json!({"delivery":"sent"})),
            ];
            let summary = run(&plan, tasks, &|| None, || unreachable!()).summary;
            assert_eq!(summary["status"], status, "{check}");
            assert_eq!(summary["steps_sent"], sent, "{check}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn args(steps: Value) -> Value {
        json!({"batch_id":"b1","interaction":3,"generation":7,"steps":steps})
    }

    fn sent(action: u64) -> StepTask {
        Box::new(move || {
            Ok(vec![
                json!({"type":"text","text":json!({"action":action,"delivery":"sent"}).to_string()}),
            ])
        })
    }

    fn summary_of(result: &RunResult) -> Value {
        serde_json::from_str(result.content[0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn parse_fills_interaction_and_generation_into_each_step() {
        let plan = parse(&args(json!([
            {"tool":"click","x":1,"y":2,"wait_ms":50},
            {"tool":"type","text":"hi"}
        ])))
        .unwrap();
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].tool, "click");
        assert_eq!(plan.steps[0].wait_ms, 50);
        assert_eq!(
            plan.steps[0].arguments,
            json!({"x":1,"y":2,"interaction":3,"generation":7})
        );
        assert_eq!(
            plan.steps[1].arguments,
            json!({"text":"hi","interaction":3,"generation":7})
        );
        assert!(plan.image);
    }

    #[test]
    fn parse_refuses_unknown_tools_owned_keys_and_bad_waits() {
        for (steps, needle) in [
            (json!([{"tool":"focus"}]), "steps[0].tool"),
            (json!([{"tool":"interaction_finish"}]), "steps[0].tool"),
            (json!([{"x":1}]), "steps[0].tool"),
            (
                json!([{"tool":"key","key":"Enter","interaction":4}]),
                "must not set interaction",
            ),
            (
                json!([{"tool":"key","key":"Enter","generation":1}]),
                "must not set generation",
            ),
            (
                json!([{"tool":"key","key":"Enter","wait_ms":5001}]),
                "wait_ms",
            ),
            (json!([]), "non-empty"),
        ] {
            let error = parse(&args(steps)).unwrap_err();
            assert!(error.contains(needle), "{error}");
        }
        let mut unknown = args(json!([{"tool":"key","key":"Enter"}]));
        unknown["retry"] = json!(true);
        assert!(
            parse(&unknown)
                .unwrap_err()
                .contains("unknown argument retry")
        );
        let mut region_without_image = args(json!([{"tool":"key","key":"Enter"}]));
        region_without_image["image"] = json!(false);
        region_without_image["region"] = json!([0, 0, 10, 10]);
        assert!(parse(&region_without_image).unwrap_err().contains("region"));
        let mut no_id = args(json!([{"tool":"key","key":"Enter"}]));
        no_id["batch_id"] = json!("  ");
        assert!(parse(&no_id).unwrap_err().contains("batch_id"));
    }

    #[test]
    fn observed_frame_guards_pointer_steps_unless_a_step_opts_out() {
        let mut raw = args(json!([
            {"tool":"click","x":1,"y":2},
            {"tool":"type","text":"hi"},
            {"tool":"drag","x":1,"y":2,"to_x":5,"to_y":6,"guard_region":[0,0,64,64]},
            {"tool":"hover","x":3,"y":4,"guard":false}
        ]));
        raw["observed_frame"] = json!(41);
        let plan = parse(&raw).unwrap();
        assert_eq!(plan.steps[0].arguments["observed_frame"], 41);
        assert!(plan.steps[1].arguments.get("observed_frame").is_none());
        assert_eq!(plan.steps[2].arguments["observed_frame"], 41);
        assert_eq!(
            plan.steps[2].arguments["guard_region"],
            json!([0, 0, 64, 64])
        );
        assert!(plan.steps[3].arguments.get("observed_frame").is_none());
        assert!(plan.steps[3].arguments.get("guard").is_none());

        let without = parse(&args(json!([{"tool":"click","x":1,"y":2}]))).unwrap();
        assert!(without.steps[0].arguments.get("observed_frame").is_none());

        let own = parse(&args(
            json!([{"tool":"click","x":1,"y":2,"observed_frame":3}]),
        ));
        assert!(own.unwrap_err().contains("must not set observed_frame"));
        let bad_guard = parse(&args(json!([{"tool":"click","x":1,"y":2,"guard":"no"}])));
        assert!(bad_guard.unwrap_err().contains("guard must be a boolean"));
        raw["observed_frame"] = json!(0);
        assert!(parse(&raw).unwrap_err().contains("observed_frame"));
    }

    #[test]
    fn parse_caps_steps_and_total_wait() {
        let many: Vec<_> = (0..=MAX_STEPS)
            .map(|_| json!({"tool":"key","key":"Tab"}))
            .collect();
        assert!(
            parse(&args(Value::Array(many)))
                .unwrap_err()
                .starts_with("quota_exceeded")
        );
        let exactly: Vec<_> = (0..MAX_STEPS)
            .map(|_| json!({"tool":"key","key":"Tab"}))
            .collect();
        assert_eq!(
            parse(&args(Value::Array(exactly))).unwrap().steps.len(),
            MAX_STEPS
        );
        let waits: Vec<_> = (0..4)
            .map(|_| json!({"tool":"key","key":"Tab","wait_ms":MAX_STEP_WAIT_MS}))
            .collect();
        assert!(
            parse(&args(Value::Array(waits)))
                .unwrap_err()
                .contains("in total")
        );
    }

    #[test]
    fn digest_ignores_key_order_but_not_content() {
        let a = json!({"batch_id":"b","steps":[{"tool":"click","x":1,"y":2}]});
        let b: Value =
            serde_json::from_str(r#"{"steps":[{"y":2,"x":1,"tool":"click"}],"batch_id":"b"}"#)
                .unwrap();
        let c = json!({"batch_id":"b","steps":[{"tool":"click","x":1,"y":3}]});
        assert_eq!(digest(&a), digest(&b));
        assert_ne!(digest(&a), digest(&c));
    }

    #[test]
    fn completed_batch_returns_receipts_and_image() {
        let plan = parse(&args(json!([
            {"tool":"click","x":1,"y":2},
            {"tool":"key","key":"Enter"}
        ])))
        .unwrap();
        let result = run(&plan, vec![sent(1), sent(2)], &|| None, || {
            Ok(vec![
                json!({"type":"text","text":json!({"frame":9}).to_string()}),
                json!({"type":"image","mimeType":"image/png","data":"AA=="}),
            ])
        });
        let summary = summary_of(&result);
        assert_eq!(summary["status"], "completed");
        assert_eq!(summary["steps_sent"], 2);
        assert_eq!(summary["steps_not_run"], 0);
        assert_eq!(summary["receipts"][1]["receipt"]["action"], 2);
        assert_eq!(summary["receipts"][0]["delivery"], "sent");
        assert_eq!(summary["image"]["status"], "included");
        assert_eq!(summary["image"]["metadata"]["frame"], 9);
        assert_eq!(result.content.len(), 2);
        assert_eq!(result.content[1]["type"], "image");
        assert_eq!(result.summary, summary);
    }

    #[test]
    fn image_off_never_calls_the_image_path() {
        let mut raw = args(json!([{"tool":"key","key":"Enter"}]));
        raw["image"] = json!(false);
        let plan = parse(&raw).unwrap();
        let result = run(&plan, vec![sent(1)], &|| None, || {
            panic!("final image must not be captured when image is false")
        });
        assert_eq!(summary_of(&result)["image"]["status"], "not_requested");
        assert_eq!(result.content.len(), 1);
    }

    #[test]
    fn failed_image_is_reported_without_hiding_the_receipts() {
        let plan = parse(&args(json!([{"tool":"key","key":"Enter"}]))).unwrap();
        let result = run(&plan, vec![sent(1)], &|| None, || {
            Err("permission_denied: masking failed".into())
        });
        let summary = summary_of(&result);
        assert_eq!(summary["status"], "completed");
        assert_eq!(summary["image"]["status"], "failed");
        assert_eq!(summary["steps_sent"], 1);
    }

    #[test]
    fn stops_at_first_unsent_step_and_runs_nothing_after_it() {
        let plan = parse(&args(json!([
            {"tool":"click","x":1,"y":2},
            {"tool":"click","x":3,"y":4},
            {"tool":"key","key":"Enter"}
        ])))
        .unwrap();
        let later = Arc::new(AtomicBool::new(false));
        let later_task = Arc::clone(&later);
        let result = run(
            &plan,
            vec![
                sent(1),
                Box::new(|| {
                    Err("stale_reference: the capture surface changed before input was sent".into())
                }),
                Box::new(move || {
                    later_task.store(true, Ordering::SeqCst);
                    Ok(vec![])
                }),
            ],
            &|| None,
            || Ok(vec![]),
        );
        assert!(!later.load(Ordering::SeqCst), "a step after a failure ran");
        let summary = summary_of(&result);
        assert_eq!(summary["status"], "failed");
        assert_eq!(summary["steps_sent"], 1);
        assert_eq!(summary["steps_not_run"], 1);
        assert_eq!(summary["failed_step"]["step"], 1);
        assert_eq!(summary["failed_step"]["delivery"], "not_sent");
        assert!(
            summary["failed_step"]["error"]
                .as_str()
                .unwrap()
                .starts_with("stale_reference")
        );
    }

    #[test]
    fn refused_receipt_keeps_its_delivery_and_is_not_retried() {
        let plan = parse(&args(json!([
            {"tool":"click","x":1,"y":2},
            {"tool":"key","key":"Enter"}
        ])))
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let result = run(
            &plan,
            vec![
                Box::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Err(
                        json!({"action":5,"delivery":"refused","error":{"kind":"not_focused"}})
                            .to_string(),
                    )
                }),
                sent(6),
            ],
            &|| None,
            || Ok(vec![]),
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let summary = summary_of(&result);
        assert_eq!(summary["failed_step"]["delivery"], "refused");
        assert_eq!(summary["failed_step"]["receipt"]["action"], 5);
        assert_eq!(summary["steps_sent"], 0);
        assert_eq!(summary["steps_not_run"], 1);
    }

    #[test]
    fn cancellation_between_steps_stops_before_the_next_step_and_skips_the_image() {
        let plan = parse(&args(json!([
            {"tool":"click","x":1,"y":2},
            {"tool":"key","key":"Enter"}
        ])))
        .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let second_ran = Arc::new(AtomicBool::new(false));
        let second = Arc::clone(&second_ran);
        let result = run(
            &plan,
            vec![
                Box::new(move || {
                    // A person takes control back while the first step returns.
                    flag.store(true, Ordering::SeqCst);
                    Ok(vec![
                        json!({"type":"text","text":json!({"action":1,"delivery":"sent"}).to_string()}),
                    ])
                }),
                Box::new(move || {
                    second.store(true, Ordering::SeqCst);
                    Ok(vec![])
                }),
            ],
            &|| {
                cancelled
                    .load(Ordering::SeqCst)
                    .then(|| "cancelled_by_person: input was taken back".to_owned())
            },
            || panic!("no image after cancellation"),
        );
        assert!(!second_ran.load(Ordering::SeqCst));
        let summary = summary_of(&result);
        assert_eq!(summary["status"], "stopped");
        assert_eq!(summary["steps_sent"], 1);
        assert_eq!(summary["steps_not_run"], 1);
        assert_eq!(summary["stopped"]["before_step"], 1);
        assert_eq!(summary["image"]["status"], "skipped");
    }

    #[test]
    fn cancellation_interrupts_a_step_wait() {
        let plan = parse(&args(json!([
            {"tool":"key","key":"Enter","wait_ms":MAX_STEP_WAIT_MS},
            {"tool":"key","key":"Tab"}
        ])))
        .unwrap();
        let polls = Cell::new(0u32);
        let started = Instant::now();
        let result = run(
            &plan,
            vec![sent(1), sent(2)],
            &|| {
                polls.set(polls.get() + 1);
                // Poll 1 is before step 0; cancel on the third poll, inside the wait.
                (polls.get() >= 3).then(|| "cancelled: batch request was cancelled".to_owned())
            },
            || Ok(vec![]),
        );
        assert!(started.elapsed() < Duration::from_millis(MAX_STEP_WAIT_MS));
        let summary = summary_of(&result);
        assert_eq!(summary["status"], "stopped");
        assert_eq!(summary["stopped"]["after_step"], 0);
        assert_eq!(summary["steps_sent"], 1);
        assert_eq!(summary["steps_not_run"], 1);
    }

    #[test]
    fn deadline_stops_before_the_next_step() {
        let plan = parse(&args(json!([
            {"tool":"key","key":"Enter"},
            {"tool":"key","key":"Tab"}
        ])))
        .unwrap();
        let result = run_with_deadline(
            &plan,
            vec![sent(1), sent(2)],
            &|| None,
            || Ok(vec![]),
            Instant::now(),
        );
        let summary = summary_of(&result);
        assert_eq!(summary["status"], "stopped");
        assert_eq!(summary["steps_sent"], 0);
        assert!(
            summary["stopped"]["reason"]
                .as_str()
                .unwrap()
                .starts_with("timeout")
        );
    }

    #[test]
    fn ledger_replays_same_payload_and_refuses_a_different_one() {
        let mut ledger = Ledger::default();
        assert!(matches!(ledger.lookup("b1", 10), Ok(Lookup::Fresh)));
        ledger.record(
            "b1".into(),
            10,
            json!({"batch_id":"b1","status":"completed","image":{"status":"included"}}),
        );
        let Ok(Lookup::Replay(summary)) = ledger.lookup("b1", 10) else {
            panic!("expected a replay");
        };
        let replay = replay_content(summary);
        let replayed: Value = serde_json::from_str(replay[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(replayed["replayed"], true);
        assert_eq!(replayed["image"]["status"], "not_replayed");
        assert_eq!(replay.len(), 1);
        assert!(
            ledger
                .lookup("b1", 11)
                .err()
                .unwrap()
                .contains("different payload")
        );
        for index in 0..LEDGER_CAPACITY {
            ledger.record(format!("other-{index}"), 1, json!({}));
        }
        assert!(matches!(ledger.lookup("b1", 11), Ok(Lookup::Fresh)));
    }
}
