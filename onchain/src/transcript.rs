//! A run's RPC answers on disk, so the run can be repeated with no network.
//!
//! A DIRECTORY, NOT ONE FILE: `index.json` maps each request (method + params, the key
//! `rpc::request_key` builds) to a file under `answers/`, and each answer is gzipped on
//! its own. One file per answer keeps every file far below the repository's 1 MB
//! added-file ceiling (a Sierra class is up to ~2.7 MB of JSON, ~0.5 MB gzipped), and
//! keeps a re-recorded transcript's diff to the answers that changed.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use eyre::{bail, eyre, Result};
use serde_json::{json, Value};

use crate::files::{self, Folder};

pub fn write(dir: &Path, endpoint: &str, answers: &BTreeMap<String, Value>) -> Result<usize> {
    let dir = Folder::named_or_made(dir)?;
    let ans = dir.folder("answers".as_ref())?;
    let mut index = BTreeMap::new();
    for (i, (key, v)) in answers.iter().enumerate() {
        let name = format!("{i:05}.json.gz");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(serde_json::to_string(v)?.as_bytes())?;
        ans.write(name.as_ref(), &gz.finish()?)?;
        index.insert(key.clone(), name);
    }
    // WHEN the answers were taken, because a replay's own clock says nothing about the
    // chain: a snapshot's `capturedAt` is the instant the data came off the node.
    let recorded_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let doc = json!({
        "format": "codetracer-cairo-onchain/rpc-transcript@1",
        "endpoint": endpoint,
        "recordedAtUnix": recorded_at,
        "answers": index,
    });
    let text = serde_json::to_string_pretty(&doc)? + "\n";
    dir.write("index.json".as_ref(), text.as_bytes())?;
    Ok(answers.len())
}

pub fn read(dir: &Path) -> Result<(String, BTreeMap<String, Value>)> {
    read_within(dir, files::MAX_TRANSCRIPT)
}

/// The same, with at most `max` bytes of answers together once unpacked.
fn read_within(dir: &Path, max: u64) -> Result<(String, BTreeMap<String, Value>)> {
    let idx_path = dir.join("index.json");
    let doc: Value = serde_json::from_str(&files::read_text(&idx_path, files::MAX_INDEX)?)?;
    if doc["format"] != "codetracer-cairo-onchain/rpc-transcript@1" {
        return Err(eyre!(
            "{}: not a transcript this tool wrote ({})",
            idx_path.display(),
            doc["format"]
        ));
    }
    let folder = Folder::named(dir)?;
    let mut total = 0;
    let mut out = BTreeMap::new();
    for (key, file) in doc["answers"].as_object().cloned().unwrap_or_default() {
        let f = file
            .as_str()
            .ok_or_else(|| eyre!("index entry for {key} is not a file name"))?;
        // A file of `answers/` itself: no other folder, and no link out of it.
        if !files::is_plain(f) || f.contains('/') {
            bail!(
                "{}: an answer's file is named {f:?}, which is no plain file name",
                idx_path.display()
            );
        }
        let packed = folder.read(&Path::new("answers").join(f), files::MAX_ANSWER)?;
        let s = files::unpack(&packed, files::MAX_ANSWER, &format!("answer {f}"))?;
        total += s.len() as u64;
        if total > max {
            bail!(
                "{}: its answers together are larger than {} MB",
                idx_path.display(),
                max >> 20
            );
        }
        out.insert(key, serde_json::from_str(&s)?);
    }
    Ok((
        doc["endpoint"].as_str().unwrap_or("transcript").to_string(),
        out,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_is_read_up_to_its_limit() {
        let dir = std::env::temp_dir().join(format!("ct-cairo-transcript-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Each answer is a little over half a megabyte.
        let answers: BTreeMap<String, Value> = (0..3)
            .map(|i| (format!("call {i}"), json!("x".repeat(600 << 10))))
            .collect();
        write(&dir, "here", &answers).unwrap();
        assert_eq!(read_within(&dir, 2 << 20).unwrap().1, answers);
        let error = read_within(&dir, 1 << 20).unwrap_err().to_string();
        assert!(error.ends_with("together are larger than 1 MB"), "{error}");
    }
}
