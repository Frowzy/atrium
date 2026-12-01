//! Runs model-written enrichment against the real Messages API (dev only).
//! The request format and the merge rules live in `lib/media::enrich`, the
//! same code Atrium will use; this file only moves bytes (with curl, a host
//! tool like QEMU, so nothing here ships).

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const BATCH: usize = 20;

fn post(body: &str, key: &str) -> Result<String, String> {
    let mut child = Command::new("curl")
        .args(["-sS", "--max-time", "120", "https://api.anthropic.com/v1/messages"])
        .args(["-H", &format!("x-api-key: {key}"), "-H", "anthropic-version: 2026-10-21", "-H", "content-type: application/json"])
        .args(["--data-binary", "@-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    child.stdin.take().unwrap().write_all(body.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let v = web::json::parse(&text).map_err(|_| format!("bad response: {}", text.chars().take(200).collect::<String>()))?;
    if let Some(msg) = v.path(&["error", "message"]).and_then(web::json::Value::as_str) {
        return Err(format!("API error: {msg}"));
    }
    let blocks = match v.get("content") {
        Some(web::json::Value::Array(b)) => b.clone(),
        _ => return Err("no content in the response".into()),
    };
    Ok(blocks.iter().filter_map(|b| b.str("text")).collect::<Vec<_>>().join(""))
}

/// Enriches every item in place. Returns (calls, approximate input tokens).
pub fn run(files: &[(String, PathBuf)], items: &mut [(String, media::Props, Vec<u8>)]) -> Result<(usize, usize), String> {
    let key = std::env::var("ANTHROPIC_API_KEY").map_err(|_| "model enrichment needs ANTHROPIC_API_KEY (not set)".to_string())?;
    let (mut calls, mut tokens) = (0, 0);
    for start in (0..items.len()).step_by(BATCH) {
        let end = (start + BATCH).min(items.len());
        let batch: Vec<media::enrich::Item> = (start..end)
            .map(|i| {
                let (ty, _, content) = &items[i];
                let is_png = content.starts_with(&[0x89, b'P', b'N', b'G']);
                media::enrich::Item {
                    n: i,
                    path: &files[i].0,
                    hint: ty,
                    text: if is_png { None } else { std::str::from_utf8(content).ok() },
                    image: is_png.then_some(("image/png", content.as_slice())),
                }
            })
            .collect();
        let body = media::enrich::request_body(&batch, media::enrich::MODEL);
        tokens += body.len() / 4;
        let answer = post(&body, &key)?;
        calls += 1;
        for (n, ty, props) in media::enrich::parse(&answer) {
            if let Some((cur_ty, cur_props, _)) = items.get_mut(n).filter(|_| (start..end).contains(&n)) {
                media::enrich::merge(cur_ty, cur_props, &ty, &props);
            }
        }
    }
    Ok((calls, tokens))
}
