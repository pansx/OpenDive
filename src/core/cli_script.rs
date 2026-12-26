//! Pure frontend Vision + Direct Input CLI script runner.
//!
//! Runs completely headless without floating pill UI, without web panel, without Skydive/OpenAI
//! network calls, and without requiring any account credentials. Accepts either a single JSON
//! command object or a JSON array of sequential steps, executes them (foreground or bound
//! background window via WGC/native_hook/wgc_msg), prints structured JSON to stdout, releases all
//! synthetic inputs & hooks cleanly, and exits immediately.

use crate::core::accounts::SharedAppState;
use crate::core::logx;
use crate::web;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CliScriptOptions {
    /// Raw JSON string (object or array), or `"-"` to read from stdin.
    pub script_json: Option<String>,
    /// Path to a JSON file containing a single step object or step array.
    pub script_file: Option<String>,
    /// Optional pre-bind target by window title / exe_name substring.
    pub window_title: Option<String>,
    /// Optional pre-bind target by HWND (decimal or 0x... hex).
    pub hwnd: Option<String>,
    /// Pre-bind mode: "auto" | "native_hook" | "wgc_msg" | "desktop" (default: "auto").
    pub bind_mode: String,
    /// Default coordinate space for vision/input steps ("frame" | "client" | "screen").
    pub default_coord_space: String,
    /// Continue executing remaining steps even if a non-optional step fails.
    pub keep_going: bool,
}

fn load_script_source(opts: &CliScriptOptions) -> Result<String, String> {
    if let Some(ref path) = opts.script_file {
        return std::fs::read_to_string(path)
            .map_err(|e| format!("Failed reading --script-file '{}': {}", path, e));
    }
    if let Some(ref raw) = opts.script_json {
        if raw.trim() == "-" {
            use std::io::Read;
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("Failed reading script JSON from stdin: {}", e))?;
            return Ok(buf);
        }
        return Ok(raw.clone());
    }
    Err("Missing script JSON (pass --cli <JSON>, --script <JSON>, or --script-file <PATH>)".to_string())
}

pub fn parse_script_steps(raw: &str) -> Result<Vec<Value>, String> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Err("Script JSON is empty".to_string());
    }
    let val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("Invalid script JSON: {}", e))?;
    match val {
        Value::Array(arr) => {
            if arr.is_empty() {
                return Err("Script JSON array is empty".to_string());
            }
            for (i, item) in arr.iter().enumerate() {
                if !item.is_object() {
                    return Err(format!("Step #{} must be a JSON object", i));
                }
            }
            Ok(arr)
        }
        Value::Object(mut obj) => {
            if let Some(Value::Array(steps)) = obj.remove("steps") {
                if steps.is_empty() {
                    return Err("Script 'steps' array is empty".to_string());
                }
                Ok(steps)
            } else {
                Ok(vec![Value::Object(obj)])
            }
        }
        _ => Err("Script JSON must be an object or an array of step objects".to_string()),
    }
}

/// Resolve `$last.a.b` or `$steps.0.a.b` references inside JSON parameters.
fn lookup_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for seg in path.split('.') {
        if seg.is_empty() {
            continue;
        }
        if let Ok(idx) = seg.parse::<usize>() {
            cur = cur.get(idx)?;
        } else {
            cur = cur.get(seg)?;
        }
    }
    Some(cur)
}

fn resolve_refs(val: &Value, last_data: Option<&Value>, step_results: &[Value]) -> Value {
    match val {
        Value::String(s) => {
            let t = s.trim();
            if let Some(rest) = t.strip_prefix("$last.") {
                if let Some(ld) = last_data {
                    if let Some(found) = lookup_path(ld, rest) {
                        return found.clone();
                    }
                    // Convenience: for vision.ocr, allow `$last.center.x` -> `$last.items.0.center.x`
                    if let Some(items0) = ld.get("items").and_then(|v| v.get(0)) {
                        if let Some(found) = lookup_path(items0, rest) {
                            return found.clone();
                        }
                    }
                }
            } else if let Some(rest) = t.strip_prefix("$steps.") {
                let mut it = rest.splitn(2, '.');
                if let (Some(idx_s), Some(sub)) = (it.next(), it.next()) {
                    if let Ok(idx) = idx_s.parse::<usize>() {
                        if let Some(step_val) = step_results.get(idx).and_then(|r| r.get("data")) {
                            if let Some(found) = lookup_path(step_val, sub) {
                                return found.clone();
                            }
                            if let Some(items0) = step_val.get("items").and_then(|v| v.get(0)) {
                                if let Some(found) = lookup_path(items0, sub) {
                                    return found.clone();
                                }
                            }
                        }
                    }
                }
            }
            val.clone()
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| resolve_refs(v, last_data, step_results))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), resolve_refs(v, last_data, step_results));
            }
            Value::Object(out)
        }
        _ => val.clone(),
    }
}

fn merge_step_params(step: &Value, default_coord_space: &str) -> (String, Value) {
    let mut params = Map::new();
    if let Some(obj) = step.as_object() {
        for (k, v) in obj {
            if !matches!(k.as_str(), "op" | "params" | "optional" | "repeat" | "interval_ms") {
                params.insert(k.clone(), v.clone());
            }
        }
        if let Some(nested) = obj.get("params").and_then(Value::as_object) {
            for (k, v) in nested {
                params.insert(k.clone(), v.clone());
            }
        }
    }
    if !params.contains_key("coord_space") && !default_coord_space.is_empty() {
        params.insert("coord_space".to_string(), json!(default_coord_space));
    }

    let op = if let Some(op_str) = step.get("op").and_then(Value::as_str) {
        op_str.trim().to_ascii_lowercase()
    } else if step.get("type").and_then(Value::as_str).is_some()
        || step.get("commands").and_then(Value::as_array).is_some()
    {
        "input.exec".to_string()
    } else {
        String::new()
    };

    // For CLI `vision.frame`, default `include_image` to false when `save_path` is provided
    // so stdout stays concise unless the caller explicitly sets `include_image: true`.
    if op == "vision.frame"
        && params.get("save_path").and_then(Value::as_str).is_some()
        && !params.contains_key("include_image")
    {
        params.insert("include_image".to_string(), json!(false));
    }

    (op, Value::Object(params))
}

fn extract_center(data: &Value) -> Option<(f64, f64)> {
    if let Some(c) = data.get("center") {
        if let (Some(x), Some(y)) = (c.get("x").and_then(Value::as_f64), c.get("y").and_then(Value::as_f64)) {
            return Some((x, y));
        }
    }
    if let Some(first) = data.get("items").and_then(|v| v.get(0)) {
        if let Some(c) = first.get("center") {
            if let (Some(x), Some(y)) = (c.get("x").and_then(Value::as_f64), c.get("y").and_then(Value::as_f64)) {
                return Some((x, y));
            }
        }
    }
    None
}

async fn execute_single_op(
    state: &Arc<SharedAppState>,
    op: &str,
    params: &Value,
) -> Result<Value, String> {
    match op {
        "ping" => Ok(json!({ "pong": true })),
        "sleep" | "wait" => {
            let ms = params
                .get("ms")
                .or_else(|| params.get("duration_ms"))
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .min(60_000);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(json!({ "slept_ms": ms }))
        }
        "windows.list" => web::exec_windows_list().await.map_err(|(_, m)| m),
        "target.status" => {
            let cid = params.get("conversation_id").and_then(Value::as_str);
            Ok(web::exec_target_status(state, cid))
        }
        "target.bind" => web::exec_target_bind(state, params).await.map_err(|(_, m)| m),
        "target.unbind" => Ok(web::exec_target_unbind(state, params)),
        "target.lock" => Ok(web::exec_target_lock(state, params)),
        "vision.frame" => web::exec_vision_frame(state, params).await.map_err(|(_, m)| m),
        "vision.pixel" => web::exec_vision_pixel(state, params).await.map_err(|(_, m)| m),
        "vision.find_color" => web::exec_vision_find_color(state, params).await.map_err(|(_, m)| m),
        "vision.ocr" => web::exec_vision_ocr(state, params).await.map_err(|(_, m)| m),
        "input.exec" => web::exec_input_commands(state, params).await.map_err(|(_, m)| m),
        "input.release" => web::exec_input_release(state, params).await.map_err(|(_, m)| m),
        "input.state" => web::exec_input_state(state, params).await.map_err(|(_, m)| m),
        "wait_color" | "vision.wait_color" => {
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5000)
                .min(120_000);
            let interval_ms = params
                .get("interval_ms")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .clamp(20, 5000);
            let expect = params
                .get("expect")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let mut attempts = 0u32;
            loop {
                attempts += 1;
                let mut res = web::exec_vision_find_color(state, params)
                    .await
                    .map_err(|(_, m)| m)?;
                let matched = res.get("matched").and_then(Value::as_bool).unwrap_or(false);
                if matched == expect {
                    if let Some(obj) = res.as_object_mut() {
                        obj.insert("attempts".to_string(), json!(attempts));
                        obj.insert("waited".to_string(), json!(true));
                    }
                    return Ok(res);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "wait_color timed out after {}ms ({} attempts, expect={})",
                        timeout_ms, attempts, expect
                    ));
                }
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
            }
        }
        "wait_ocr" | "vision.wait_ocr" => {
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5000)
                .min(120_000);
            let interval_ms = params
                .get("interval_ms")
                .and_then(Value::as_u64)
                .unwrap_or(250)
                .clamp(50, 5000);
            let expect = params
                .get("expect")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let mut attempts = 0u32;
            loop {
                attempts += 1;
                let mut res = web::exec_vision_ocr(state, params)
                    .await
                    .map_err(|(_, m)| m)?;
                let count = res.get("count").and_then(Value::as_u64).unwrap_or(0);
                let found = count > 0;
                if found == expect {
                    if let Some(obj) = res.as_object_mut() {
                        obj.insert("attempts".to_string(), json!(attempts));
                        obj.insert("waited".to_string(), json!(true));
                    }
                    return Ok(res);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "wait_ocr timed out after {}ms ({} attempts, expect={})",
                        timeout_ms, attempts, expect
                    ));
                }
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
            }
        }
        "click_color" | "vision.click_color" => {
            let found = if params.get("timeout_ms").is_some() {
                Box::pin(execute_single_op(state, "wait_color", params)).await?
            } else {
                let res = web::exec_vision_find_color(state, params)
                    .await
                    .map_err(|(_, m)| m)?;
                if !res.get("matched").and_then(Value::as_bool).unwrap_or(false) {
                    return Err("click_color: color not found".to_string());
                }
                res
            };
            let (cx, cy) =
                extract_center(&found).ok_or_else(|| "click_color: missing center".to_string())?;
            let ox = params.get("offset_x").and_then(Value::as_f64).unwrap_or(0.0);
            let oy = params.get("offset_y").and_then(Value::as_f64).unwrap_or(0.0);
            let button = params.get("button").and_then(Value::as_str).unwrap_or("left");
            let count = params.get("count").and_then(Value::as_u64).unwrap_or(1);
            let coord_space = params
                .get("coord_space")
                .and_then(Value::as_str)
                .unwrap_or("frame");
            let click_params = json!({
                "coord_space": coord_space,
                "type": "click",
                "x": (cx + ox).round() as i32,
                "y": (cy + oy).round() as i32,
                "button": button,
                "count": count,
            });
            let click_res = web::exec_input_commands(state, &click_params)
                .await
                .map_err(|(_, m)| m)?;
            Ok(json!({
                "clicked": { "x": (cx + ox).round() as i32, "y": (cy + oy).round() as i32, "button": button, "count": count },
                "color": found,
                "input": click_res,
            }))
        }
        "click_ocr" | "vision.click_ocr" => {
            let found = if params.get("timeout_ms").is_some() {
                Box::pin(execute_single_op(state, "wait_ocr", params)).await?
            } else {
                let res = web::exec_vision_ocr(state, params)
                    .await
                    .map_err(|(_, m)| m)?;
                if res.get("count").and_then(Value::as_u64).unwrap_or(0) == 0 {
                    return Err("click_ocr: no matching text found".to_string());
                }
                res
            };
            let (cx, cy) =
                extract_center(&found).ok_or_else(|| "click_ocr: missing center".to_string())?;
            let ox = params.get("offset_x").and_then(Value::as_f64).unwrap_or(0.0);
            let oy = params.get("offset_y").and_then(Value::as_f64).unwrap_or(0.0);
            let button = params.get("button").and_then(Value::as_str).unwrap_or("left");
            let count = params.get("count").and_then(Value::as_u64).unwrap_or(1);
            let coord_space = params
                .get("coord_space")
                .and_then(Value::as_str)
                .unwrap_or("frame");
            let click_params = json!({
                "coord_space": coord_space,
                "type": "click",
                "x": (cx + ox).round() as i32,
                "y": (cy + oy).round() as i32,
                "button": button,
                "count": count,
            });
            let click_res = web::exec_input_commands(state, &click_params)
                .await
                .map_err(|(_, m)| m)?;
            Ok(json!({
                "clicked": { "x": (cx + ox).round() as i32, "y": (cy + oy).round() as i32, "button": button, "count": count },
                "ocr": found,
                "input": click_res,
            }))
        }
        other => Err(format!(
            "Unsupported CLI op '{}'. Supported: windows.list, target.bind/unbind/status/lock, vision.frame/pixel/find_color/ocr, input.exec/release/state, sleep, wait_color, wait_ocr, click_color, click_ocr (or shorthand input object with `type`)",
            other
        )),
    }
}

/// Entrypoint for `--cli` / `--script` / `--script-file`. Returns process exit code.
pub fn run_cli_script(opts: CliScriptOptions, shared: Arc<SharedAppState>) -> i32 {
    let t_total = Instant::now();
    let raw = match load_script_source(&opts) {
        Ok(s) => s,
        Err(e) => {
            println!("{}", json!({ "ok": false, "error": e }));
            return 1;
        }
    };
    let steps = match parse_script_steps(&raw) {
        Ok(s) => s,
        Err(e) => {
            println!("{}", json!({ "ok": false, "error": e }));
            return 1;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            println!(
                "{}",
                json!({ "ok": false, "error": format!("Failed starting Tokio runtime: {}", e) })
            );
            return 1;
        }
    };

    let (ok, output_json) = rt.block_on(async move {
        // Optional CLI-level pre-bind before running the script steps.
        let mut pre_bind_info: Option<Value> = None;
        if opts.hwnd.is_some() || opts.window_title.is_some() {
            let mut bind_params = Map::new();
            bind_params.insert("mode".to_string(), json!(opts.bind_mode));
            if let Some(ref h) = opts.hwnd {
                bind_params.insert("hwnd".to_string(), json!(h));
            }
            if let Some(ref t) = opts.window_title {
                bind_params.insert("title".to_string(), json!(t));
            }
            match web::exec_target_bind(&shared, &Value::Object(bind_params)).await {
                Ok(v) => pre_bind_info = Some(v),
                Err((_, e)) => {
                    return (
                        false,
                        json!({
                            "ok": false,
                            "elapsed_ms": (t_total.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
                            "error": format!("Pre-bind failed: {}", e),
                            "steps": [],
                        }),
                    );
                }
            }
        }

        let mut results: Vec<Value> = Vec::with_capacity(steps.len());
        let mut last_data: Option<Value> = None;
        let mut overall_ok = true;
        let mut first_error: Option<String> = None;

        'outer: for (idx, raw_step) in steps.iter().enumerate() {
            let optional = raw_step
                .get("optional")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let repeat = raw_step
                .get("repeat")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 1000);
            let repeat_interval_ms = raw_step
                .get("interval_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(30_000);

            for iter_idx in 0..repeat {
                let resolved_step = resolve_refs(raw_step, last_data.as_ref(), &results);
                let (op, params) = merge_step_params(&resolved_step, &opts.default_coord_space);
                let t_step = Instant::now();
                let res = execute_single_op(&shared, &op, &params).await;
                let elapsed_ms = (t_step.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;

                match res {
                    Ok(data) => {
                        last_data = Some(data.clone());
                        results.push(json!({
                            "index": idx,
                            "iteration": iter_idx,
                            "op": op,
                            "ok": true,
                            "elapsed_ms": elapsed_ms,
                            "data": data,
                        }));
                    }
                    Err(err) => {
                        results.push(json!({
                            "index": idx,
                            "iteration": iter_idx,
                            "op": op,
                            "ok": false,
                            "optional": optional,
                            "elapsed_ms": elapsed_ms,
                            "error": err,
                        }));
                        if !optional {
                            overall_ok = false;
                            if first_error.is_none() {
                                first_error = Some(format!("step[{}] ({}): {}", idx, op, err));
                            }
                            if !opts.keep_going {
                                break 'outer;
                            }
                        }
                    }
                }
                if iter_idx + 1 < repeat && repeat_interval_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(repeat_interval_ms)).await;
                }
            }
        }

        // Guaranteed teardown: release any held inputs and unbind target (cleanly unloading DLL hook)
        let _ = web::exec_input_release(&shared, &json!({})).await;
        let _ = web::exec_target_unbind(&shared, &json!({}));
        logx::info(
            "CLI",
            &format!(
                "CLI script finished: ok={} steps={} elapsed={:.1}ms",
                overall_ok,
                results.len(),
                t_total.elapsed().as_secs_f64() * 1000.0
            ),
        );

        let summary = json!({
            "ok": overall_ok,
            "elapsed_ms": (t_total.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
            "target": pre_bind_info,
            "step_count": results.len(),
            "error": first_error,
            "last": last_data,
            "steps": results,
        });
        (overall_ok, summary)
    });

    println!(
        "{}",
        serde_json::to_string_pretty(&output_json).unwrap_or_else(|_| "{}".to_string())
    );
    if ok {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_object_array_and_steps_wrapper() {
        let s1 = parse_script_steps(r#"{"op":"ping"}"#).unwrap();
        assert_eq!(s1.len(), 1);
        let s2 = parse_script_steps(r#"[{"op":"ping"},{"type":"sleep","ms":20}]"#).unwrap();
        assert_eq!(s2.len(), 2);
        let s3 = parse_script_steps(r#"{"steps":[{"op":"ping"}]}"#).unwrap();
        assert_eq!(s3.len(), 1);
    }

    #[test]
    fn resolves_last_and_steps_coordinate_refs() {
        let last = json!({
            "items": [{ "text": "商店", "center": { "x": 320, "y": 480 } }]
        });
        let step_results = vec![json!({
            "index": 0,
            "ok": true,
            "data": { "center": { "x": 111, "y": 222 } }
        })];
        let step = json!({
            "type": "click",
            "x": "$last.center.x",
            "y": "$steps.0.center.y"
        });
        let resolved = resolve_refs(&step, Some(&last), &step_results);
        assert_eq!(resolved["x"], json!(320));
        assert_eq!(resolved["y"], json!(222));
    }

    #[test]
    fn shorthand_input_maps_to_input_exec() {
        let (op, params) = merge_step_params(&json!({"type": "click", "x": 100, "y": 200}), "frame");
        assert_eq!(op, "input.exec");
        assert_eq!(params["type"], json!("click"));
        assert_eq!(params["coord_space"], json!("frame"));
    }
}
