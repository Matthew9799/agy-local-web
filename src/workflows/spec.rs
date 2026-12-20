use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

pub const MAX_STEPS: usize = 16;
pub const MAX_PROMPT_LEN: usize = 16_000;
pub const MAX_TITLE_LEN: usize = 120;

fn norm_on_error(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("stop").trim().to_ascii_lowercase().as_str() {
        "continue" => "continue",
        "retry_step" => "retry_step",
        _ => "stop",
    }
}

fn norm_exec(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
        "subagent" => "subagent",
        "direct" => "direct",
        _ => "auto",
    }
}

fn normalize_single_step(i: usize, raw: &Value) -> Result<Value, String> {
    let Some(obj) = raw.as_object() else {
        return Err(format!("Step {}: must be an object", i + 1));
    };
    let prompt = obj
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if prompt.is_empty() {
        return Err(format!("Step {}: prompt is required", i + 1));
    }
    if prompt.chars().count() > MAX_PROMPT_LEN {
        return Err(format!(
            "Step {}: prompt exceeds {MAX_PROMPT_LEN} chars",
            i + 1
        ));
    }
    let deps_val = obj.get("depends_on").cloned().unwrap_or_else(|| json!([]));
    let Some(deps_arr) = deps_val.as_array() else {
        return Err(format!(
            "Step {}: depends_on must be a list of 1-based step numbers",
            i + 1
        ));
    };
    let mut deps = Vec::new();
    for d in deps_arr {
        let Some(n) = d.as_i64() else {
            return Err(format!(
                "Step {}: depends_on must be a list of 1-based step numbers",
                i + 1
            ));
        };
        if n < 1 {
            return Err(format!(
                "Step {}: depends_on must be a list of 1-based step numbers",
                i + 1
            ));
        }
        deps.push(n);
    }
    deps.sort_unstable();
    deps.dedup();

    let title_raw = obj
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let title: String = if title_raw.is_empty() {
        format!("Step {}", i + 1)
    } else {
        title_raw.chars().take(MAX_TITLE_LEN).collect()
    };
    let level = obj
        .get("level")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .clamp(0, MAX_STEPS as i64);
    let conversation = obj
        .get("conversation")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("self")
        .to_string();
    let role: String = obj
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(60)
        .collect();
    let model: String = obj
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect();
    let workspace: String = obj
        .get("workspace")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect();
    let read_only = obj
        .get("read_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let use_subagent = obj
        .get("use_subagent")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let exec = norm_exec(obj.get("exec").and_then(|v| v.as_str()));
    let on_error = norm_on_error(obj.get("on_error").and_then(|v| v.as_str()));
    let max_retries = obj
        .get("max_retries")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .clamp(0, 3);

    Ok(json!({
        "title": title,
        "prompt": prompt,
        "level": level,
        "depends_on": deps,
        "conversation": conversation,
        "role": role,
        "model": model,
        "workspace": workspace,
        "read_only": read_only,
        "use_subagent": use_subagent,
        "exec": exec,
        "on_error": on_error,
        "max_retries": max_retries,
    }))
}

fn check_dag_acyclic(out: &[Value]) -> Result<(), String> {
    let n = out.len() as i64;
    for (i, s) in out.iter().enumerate() {
        if let Some(arr) = s["depends_on"].as_array() {
            for d in arr {
                let dn = d.as_i64().unwrap_or(0);
                if dn > n {
                    return Err(format!(
                        "Step {}: depends_on references step {dn} (only {n} steps)",
                        i + 1
                    ));
                }
                if dn == (i as i64 + 1) {
                    return Err(format!("Step {}: cannot depend on itself", i + 1));
                }
            }
        }
    }

    let mut state = vec![0u8; out.len()];
    fn visit(
        idx: usize,
        out: &[Value],
        state: &mut [u8],
        stack: &mut Vec<usize>,
    ) -> Result<(), String> {
        if state[idx] == 2 {
            return Ok(());
        }
        if state[idx] == 1 {
            let pos = stack.iter().position(|&x| x == idx).unwrap_or(0);
            let mut cycle: Vec<String> = stack[pos..].iter().map(|x| (x + 1).to_string()).collect();
            cycle.push((idx + 1).to_string());
            return Err(format!(
                "Workflow has a dependency cycle: {}",
                cycle.join(" -> ")
            ));
        }
        state[idx] = 1;
        stack.push(idx);
        if let Some(arr) = out[idx]["depends_on"].as_array() {
            for d in arr {
                let dep_idx = (d.as_i64().unwrap_or(1) - 1) as usize;
                visit(dep_idx, out, state, stack)?;
            }
        }
        stack.pop();
        state[idx] = 2;
        Ok(())
    }
    for i in 0..out.len() {
        let mut stack = Vec::new();
        visit(i, out, &mut state, &mut stack)?;
    }
    Ok(())
}

pub fn normalize_spec(steps: &[Value]) -> Result<Vec<Value>, String> {
    if steps.is_empty() {
        return Err("A workflow needs at least one step".to_string());
    }
    if steps.len() > MAX_STEPS {
        return Err(format!("A workflow may have at most {MAX_STEPS} steps"));
    }
    let mut out = Vec::with_capacity(steps.len());
    for (i, raw) in steps.iter().enumerate() {
        out.push(normalize_single_step(i, raw)?);
    }
    check_dag_acyclic(&out)?;
    Ok(out)
}

pub fn parse_deps(s: &Value) -> Vec<usize> {
    if let Some(arr) = s.get("depends_on").and_then(|v| v.as_array()) {
        return arr
            .iter()
            .filter_map(|v| v.as_i64())
            .filter(|&n| n >= 1)
            .map(|n| n as usize)
            .collect();
    }
    if let Some(raw) = s.get("depends_on_json").and_then(|v| v.as_str()) {
        if let Ok(arr) = serde_json::from_str::<Vec<i64>>(raw) {
            return arr
                .into_iter()
                .filter(|&n| n >= 1)
                .map(|n| n as usize)
                .collect();
        }
    }
    Vec::new()
}

pub fn compute_levels(steps: &[Value]) -> Vec<Vec<usize>> {
    let n = steps.len();
    if n == 0 {
        return Vec::new();
    }
    fn calc_depth(
        idx: usize,
        steps: &[Value],
        memo: &mut [Option<i64>],
        visiting: &mut [bool],
    ) -> i64 {
        if let Some(d) = memo[idx] {
            return d;
        }
        if visiting[idx] {
            return 0;
        }
        visiting[idx] = true;
        let deps = parse_deps(&steps[idx]);
        let hint = steps[idx]
            .get("level")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .clamp(0, MAX_STEPS as i64);
        let max_dep = deps
            .into_iter()
            .filter(|&d| d >= 1 && d <= steps.len())
            .map(|d| calc_depth(d - 1, steps, memo, visiting))
            .max()
            .unwrap_or(-1);
        visiting[idx] = false;
        let val = hint.max(max_dep.saturating_add(1));
        memo[idx] = Some(val);
        val
    }

    let mut memo = vec![None; n];
    let mut visiting = vec![false; n];
    let mut by_lvl: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let lvl = calc_depth(i, steps, &mut memo, &mut visiting).max(0);
        by_lvl.entry(lvl).or_default().push(i);
    }

    by_lvl.into_values().collect()
}

pub fn interpolate(prompt: &str, results: &HashMap<String, (String, f64)>) -> String {
    if !prompt.contains("{{") {
        return prompt.to_string();
    }
    static RE_PREV: OnceLock<Regex> = OnceLock::new();
    let re = RE_PREV.get_or_init(|| Regex::new(r"\{\{\s*(?:prev|prev_result)\s*\}\}").unwrap());

    let text = results
        .values()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|v| v.0.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("(no result)");
    const MAX_INTERPOLATED_BYTES: usize = 64 * 1024;
    let mut out = String::with_capacity(prompt.len().min(MAX_INTERPOLATED_BYTES));
    let mut last = 0usize;
    for m in re.find_iter(prompt) {
        out.push_str(&prompt[last..m.start()]);
        let rem = MAX_INTERPOLATED_BYTES.saturating_sub(out.len());
        if rem == 0 {
            out.push_str("...[truncated]");
            return out;
        }
        if text.len() <= rem {
            out.push_str(text);
        } else {
            let mut end = rem;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&text[..end]);
            out.push_str("...[truncated]");
            return out;
        }
        last = m.end();
    }
    out.push_str(&prompt[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_levels_handles_forward_dependencies() {
        // Step 1 depends on Step 2, Step 2 depends on Step 3
        let steps = vec![
            json!({"title": "A", "prompt": "p", "depends_on": [2]}),
            json!({"title": "B", "prompt": "p", "depends_on": [3]}),
            json!({"title": "C", "prompt": "p", "depends_on": []}),
        ];
        let levels = compute_levels(&steps);
        assert_eq!(levels, vec![vec![2], vec![1], vec![0]]);
    }

    #[test]
    fn interpolate_preserves_literal_dollar_sequences() {
        let mut res = HashMap::new();
        res.insert(
            "s1".to_string(),
            ("cost is $0 and $1 $PATH".to_string(), 1.0),
        );
        assert_eq!(
            interpolate("Output: {{prev}} / {{prev_result}}", &res),
            "Output: cost is $0 and $1 $PATH / cost is $0 and $1 $PATH"
        );
    }

    #[test]
    fn interpolate_is_single_pass() {
        let mut res = HashMap::new();
        res.insert(
            "s1".to_string(),
            ("literal {{prev_result}}".to_string(), 1.0),
        );
        assert_eq!(
            interpolate("X: {{prev}}", &res),
            "X: literal {{prev_result}}"
        );
    }
}
