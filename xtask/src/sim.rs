//! The host simulator: Atrium's import, Vault and shell logic on Linux, no
//! QEMU. It links the same crates the servers do (`media` from mediad,
//! `vault` from vaultd, `shell` from the conductor, `ui` from glass), so a
//! result here is a result there; only the plumbing (drivers, IPC, TLS) is
//! left out.
//!
//!   cargo xtask sim [--import v1|v2|oracle|model] [--png PATH] [PROGRAM | undo | approve]...

use crate::bench::Truth;
use shell::{Outcome, Row, Shell, Store};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use vault::{BlockDevice, Change, Vault};

pub struct Ram(pub Vec<u8>);

impl BlockDevice for Ram {
    fn sectors(&self) -> u64 {
        (self.0.len() / 512) as u64
    }
    fn read(&mut self, s: u64, buf: &mut [u8]) -> Result<(), vault::Error> {
        let at = s as usize * 512;
        buf.copy_from_slice(self.0.get(at..at + buf.len()).ok_or(vault::Error::Io)?);
        Ok(())
    }
    fn write(&mut self, s: u64, buf: &[u8]) -> Result<(), vault::Error> {
        let at = s as usize * 512;
        self.0.get_mut(at..at + buf.len()).ok_or(vault::Error::Io)?.copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), vault::Error> {
        Ok(())
    }
}

pub type SimVault = Vault<Ram>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Import {
    /// M1.2's heuristics (what mediad ships).
    V1,
    /// The tolerant local parser plus duplicate detection.
    V2,
    /// A perfect enricher: ground truth written as if a model had read every
    /// file correctly. The ceiling, not a result.
    Oracle,
    /// Real model-written enrichment (needs ANTHROPIC_API_KEY).
    Model,
}

impl Import {
    pub fn parse(s: &str) -> Option<Import> {
        Some(match s {
            "v1" => Import::V1,
            "v2" => Import::V2,
            "oracle" => Import::Oracle,
            "model" => Import::Model,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Import::V1 => "v1 heuristics",
            Import::V2 => "v2 tolerant heuristics",
            Import::Oracle => "oracle enrichment (ceiling)",
            Import::Model => "model enrichment",
        }
    }
}

pub const IMPORT_CAUSE: &str = "import/ATRIUM-USB/1";

/// Every file under `root`, by relative path, sorted.
pub fn walk(root: &Path) -> Vec<(String, PathBuf)> {
    fn go(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                go(&p, root, out);
            } else {
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), p));
            }
        }
    }
    let mut out = Vec::new();
    go(root, root, &mut out);
    out.sort();
    out
}

fn mtime_iso(p: &Path) -> Option<String> {
    let secs = fs::metadata(p).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let (y, m, d) = crate::corpus::civil(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    Some(format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60))
}

pub struct Imported {
    pub vault: SimVault,
    pub summary: String,
    pub ms: f64,
    pub files: usize,
    /// Model calls and approximate tokens spent on enrichment.
    pub calls: usize,
    pub tokens_in: usize,
}

fn oracle_props(ty: &mut String, props: &mut media::Props, t: &Truth) {
    use media::set_prop;
    *ty = t.kind.clone();
    match t.kind.as_str() {
        "receipt" => {
            set_prop(props, "date", &t.date);
            set_prop(props, "merchant", &t.merchant);
            set_prop(props, "amount", &t.amount);
            set_prop(props, "currency", "EUR");
        }
        "statement" => set_prop(props, "month", &t.date),
        "note" | "document" => set_prop(props, "topic", &t.topic),
        _ => {}
    }
    if !t.dup_of.is_empty() {
        set_prop(props, "duplicate_of", &t.dup_of);
    }
    set_prop(props, "enriched_by_model", "oracle");
}

/// Imports the corpus at `root` into a fresh in-memory Vault, as mediad would.
pub fn import(root: &Path, how: Import, truth: &HashMap<String, Truth>) -> Result<Imported, String> {
    let t0 = Instant::now();
    let files = walk(root);
    let mut items: Vec<(String, media::Props, Vec<u8>)> = Vec::new();
    for (rel, abs) in &files {
        let content = fs::read(abs).map_err(|e| e.to_string())?;
        let name = rel.rsplit('/').next().unwrap();
        let info = media::FileInfo { name, path: rel, size: content.len() as u64, modified: mtime_iso(abs) };
        let (ty, props) = match how {
            Import::V1 | Import::Model => media::classify(&info, &content),
            Import::V2 | Import::Oracle => media::tolerant::classify(&info, &content),
        };
        let mut ty = ty.to_string();
        let mut props = props;
        if how == Import::Oracle {
            if let Some(t) = truth.get(rel) {
                oracle_props(&mut ty, &mut props, t);
            }
        }
        items.push((ty, props, content));
    }
    let (mut calls, mut tokens_in) = (0, 0);
    if how == Import::Model {
        (calls, tokens_in) = crate::enrich::run(&files, &mut items)?;
    }
    if how == Import::V2 {
        // Byte-identical files: the earliest-modified copy is the original.
        let mut first: HashMap<String, (String, String)> = HashMap::new();
        for (_, props, _) in items.iter() {
            let (Some(d), Some(p)) = (media::prop(props, "digest"), media::prop(props, "path")) else { continue };
            let key = (media::prop(props, "modified").unwrap_or("").to_string(), p.to_string());
            let e = first.entry(d.to_string()).or_insert_with(|| key.clone());
            if key < *e {
                *e = key;
            }
        }
        for (_, props, _) in items.iter_mut() {
            let (Some(d), Some(p)) = (media::prop(props, "digest").map(String::from), media::prop(props, "path").map(String::from)) else { continue };
            if let Some((_, orig)) = first.get(&d).filter(|(_, orig)| *orig != p) {
                let orig = orig.clone();
                media::set_prop(props, "duplicate_of", &orig);
            }
        }
    }
    let mut v = Vault::format(Ram(vec![0; 64 << 20]), 0x5EED, 0).map_err(|e| format!("{e:?}"))?;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (ty, mut props, content) in items {
        props.push(("source".into(), "media:ATRIUM-USB".into()));
        *counts.entry(ty.clone()).or_default() += 1;
        v.put(Change { ty, props, content, actor: "import".into(), cause: IMPORT_CAUSE.into(), ..Default::default() })
            .map_err(|e| format!("{e:?}"))?;
    }
    v.commit().map_err(|e| format!("{e:?}"))?;
    let mut counts: Vec<(String, usize)> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let summary = counts.iter().map(|(t, n)| format!("{n} {}", shell::plural(t, *n))).collect::<Vec<_>>().join(", ");
    Ok(Imported { vault: v, summary, ms: t0.elapsed().as_secs_f64() * 1000.0, files: files.len(), calls, tokens_in })
}

/// Every live object, for before/after comparisons.
pub fn snapshot(v: &mut SimVault) -> Vec<(u64, String, Vec<(String, String)>, Vec<u8>)> {
    let rows: Vec<Row> = v.rows(None).unwrap();
    rows.into_iter().map(|r| (r.id, r.ty.clone(), r.props.clone(), v.content(r.id).unwrap_or_default())).collect()
}

pub fn describe(o: &Outcome) -> String {
    match o {
        Outcome::Shown(v) => {
            let mut s = v.summary();
            if let shell::view::Body::Table { rows, .. } = &v.body {
                if rows.len() > 3 {
                    s += &format!("\n  ({} rows in all; the person sees every one)", rows.len());
                }
            }
            s
        }
        other => other.for_model(),
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut how = Import::V1;
    let mut png: Option<PathBuf> = None;
    let mut programs = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--import" => how = it.next().and_then(|s| Import::parse(s)).ok_or("--import v1|v2|oracle|model")?,
            "--png" => png = Some(it.next().ok_or("--png PATH")?.into()),
            p => programs.push(p.to_string()),
        }
    }
    let media = crate::root().join("target/media");
    crate::corpus::build(&media)?;
    let truth = crate::bench::load_truth(&media)?;
    let imp = import(&media, how, &truth)?;
    println!("import ({}): {} files in {:.0} ms: {}", how.name(), imp.files, imp.ms, imp.summary);
    if imp.calls > 0 {
        println!("  enrichment: {} model calls, ~{} input tokens", imp.calls, imp.tokens_in);
    }
    let mut v = imp.vault;
    let mut sh = Shell::new("Sim");
    sh.record(IMPORT_CAUSE, "person", &format!("import {} files", imp.files), imp.files, 0);
    if programs.is_empty() {
        println!("schema:\n{}", shell::tools::schema(&v.rows(None)?));
    }
    for (i, p) in programs.iter().enumerate() {
        let t0 = Instant::now();
        let out = match shell::reflex::Reflex::default().lookup(p) {
            Some(shell::reflex::Local::Undo) => sh.undo(&mut v, None, i as u64 + 1),
            Some(shell::reflex::Local::Approve) => sh.approve(&mut v, i as u64 + 1),
            _ => sh.run(&mut v, p, "claude", None, false, i as u64 + 1),
        };
        println!("› {p}\n{}\n  ({:.2} ms)", describe(&out), t0.elapsed().as_secs_f64() * 1000.0);
    }
    if let Some(path) = png {
        crate::screen::render(&sh, "", &path)?;
        println!("screen: {}", path.display());
    }
    Ok(())
}
