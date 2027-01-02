//! Binding a class on chain to the build that produced it, so a class can be shown with
//! its verified source.
//!
//! A declared class carries no debug info, so on its own a pc maps to a Sierra statement
//! and no further. A build of the class's published source DOES carry it — the names of
//! every user function, type and libfunc, and from Cairo 2.8 on (with
//! `add-statements-code-locations-debug-info`) a Cairo file:line per statement — but a
//! build is a claim about the class, and a source shown beside a trace is worth nothing
//! (worse, it misleads) until that claim is checked against the chain.
//!
//! THE CHECK IS ON THE SIERRA PROGRAM ITSELF, NOT ON A NAME. `bind-class` compares the
//! build with the chain's own `getClass` answer component by component — the Sierra
//! program felts, the entry points, the class version, the ABI — and recomputes the class
//! hash from the chain's answer so the answer is known to be the class. Only when all of
//! them agree is a binding written. Because the two Sierra programs are the same felts,
//! statement `i` of the build IS statement `i` of the class the executor ran, so the
//! build's debug info applies to the recording statement for statement, with nothing
//! inferred. A trace re-checks the one thing it can (the Sierra program hash) before it
//! uses a binding, so a binding for a different class is never applied.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use cairo_lang_sierra::debug_info::DebugInfo;
use cairo_lang_starknet_classes::contract_class::ContractClass as CairoLangContractClass;
use eyre::{bail, eyre, Result};
use serde_json::{json, Value};
use starknet_api::core::ClassHash;
use starknet_api::state::SierraContractClass;
use starknet_types_core::felt::Felt;
use starknet_types_core::hash::{Poseidon, StarkHash};

use crate::files::{self, shown, Folder};
use crate::state::ClassRecord;

pub const FORMAT: &str = "codetracer-cairo-onchain/class-source@1";

/// A binding as `bind-class` writes it, read back for a trace.
#[derive(Clone)]
pub struct Binding {
    pub class_hash: ClassHash,
    pub sierra_program_hash: Felt,
    pub debug_info: DebugInfo,
    /// Per Sierra statement, `(file, line, column)` — 1-based — or none.
    pub locations: Vec<Option<(usize, u32, u32)>>,
    /// Per file index: its stable path, and its text when the binding embeds it.
    pub files: Vec<(String, Option<String>)>,
    /// The whole document, so a report can publish what it says about the build.
    pub doc: Value,
}

/// What a class's recording gained from its binding.
#[derive(Clone, Debug, Default)]
pub struct Bound {
    /// CASM offset -> the Cairo function whose code starts there.
    pub function_at: BTreeMap<usize, String>,
    /// Whether any statement carries a Cairo file:line (Cairo 2.8+ builds only).
    pub code_locations: bool,
    /// pc -> `(file, line, column)` for every pc whose statement has a location in a file
    /// the binding embeds. A pc absent here stays on its CASM listing line.
    pub pc_location: HashMap<usize, (usize, u32, u32)>,
    /// The embedded files, by index: stable path and text.
    pub files: Vec<(String, Option<String>)>,
    pub provenance: Value,
}

fn read_json(p: &Path) -> Result<Value> {
    Ok(serde_json::from_str(&files::read_text(
        p,
        files::MAX_DOCUMENT,
    )?)?)
}

fn felts(v: &Value) -> Result<Vec<Felt>> {
    v.as_array()
        .ok_or_else(|| eyre!("sierra_program is not an array"))?
        .iter()
        .map(|f| {
            f.as_str()
                .and_then(|s| Felt::from_hex(s).ok())
                .ok_or_else(|| eyre!("sierra_program holds a non-felt: {f}"))
        })
        .collect()
}

fn entry_points(v: &Value) -> Result<BTreeMap<String, Vec<(Felt, u64)>>> {
    let mut out = BTreeMap::new();
    for (k, list) in v.as_object().ok_or_else(|| eyre!("entry_points_by_type"))? {
        let mut eps = vec![];
        for ep in list.as_array().cloned().unwrap_or_default() {
            let sel = ep["selector"]
                .as_str()
                .and_then(|s| Felt::from_hex(s).ok())
                .ok_or_else(|| eyre!("entry point without a selector"))?;
            let idx = ep["function_idx"]
                .as_u64()
                .ok_or_else(|| eyre!("entry point without a function_idx"))?;
            eps.push((sel, idx));
        }
        eps.sort();
        out.insert(k.to_uppercase(), eps);
    }
    Ok(out)
}

/// `bind-class`: compare a build with the chain's class and, only if every component
/// agrees, write the binding. A disagreement is an error naming the component — the build
/// is discarded and never displayed, not published with a caveat.
pub fn bind(
    chain_class: &Path,
    built: &Path,
    class_hash: Felt,
    build: Value,
    folders: &SourceFolders,
    embed: bool,
) -> Result<Value> {
    let mut chain = read_json(chain_class)?;
    // A transcript answer is the JSON-RPC envelope; a bare class is accepted too.
    if let Some(r) = chain.get("result") {
        chain = r.clone();
    }
    let built_doc = read_json(built)?;

    // The chain's answer must BE the class: its own components hash to the class hash.
    let chain_sierra: SierraContractClass = serde_json::from_value(chain.clone())
        .map_err(|e| eyre!("the chain answer is not a Sierra class: {e}"))?;
    let recomputed = chain_sierra.calculate_class_hash();
    if recomputed.0 != class_hash {
        bail!(
            "the chain answer hashes to {}, not to the class {} it was asked for",
            recomputed.0.to_hex_string(),
            class_hash.to_hex_string()
        );
    }

    let mut compared = serde_json::Map::new();
    let cs = felts(&chain["sierra_program"])?;
    let bs = felts(&built_doc["sierra_program"])?;
    if cs != bs {
        let at = cs.iter().zip(&bs).position(|(a, b)| a != b);
        bail!(
            "NO MATCH on the Sierra program: chain {} felts, build {} felts, first difference at {}",
            cs.len(),
            bs.len(),
            at.map_or("the end of the shorter".to_string(), |i| format!("felt {i}"))
        );
    }
    compared.insert(
        "sierraProgram".into(),
        json!(format!("equal, {} felts", cs.len())),
    );
    if entry_points(&chain["entry_points_by_type"])?
        != entry_points(&built_doc["entry_points_by_type"])?
    {
        bail!("NO MATCH on the entry points");
    }
    compared.insert("entryPoints".into(), json!("equal"));
    if chain["contract_class_version"] != built_doc["contract_class_version"] {
        bail!(
            "NO MATCH on the class version: chain {} build {}",
            chain["contract_class_version"],
            built_doc["contract_class_version"]
        );
    }
    compared.insert("contractClassVersion".into(), json!("equal"));
    // The chain holds the ABI as the string the declarer sent; the build writes it as
    // JSON. The class hash is over the string, which is why the hash is recomputed from
    // the chain's answer above rather than from the build; here the two are compared as
    // what they say.
    let chain_abi: Value = chain["abi"]
        .as_str()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    if chain_abi != built_doc["abi"] {
        bail!("NO MATCH on the ABI");
    }
    compared.insert("abi".into(), json!("equal as JSON"));
    compared.insert(
        "classHash".into(),
        json!("recomputed from the chain's answer: equal"),
    );

    let debug = built_doc
        .get("sierra_program_debug_info")
        .filter(|d| !d.is_null())
        .ok_or_else(|| eyre!("the build carries no sierra_program_debug_info"))?;
    let parsed: DebugInfo = serde_json::from_value(debug.clone())
        .map_err(|e| eyre!("sierra_program_debug_info: {e}"))?;
    if parsed.user_func_names.is_empty() {
        bail!(
            "the build's debug info names no function — build with `sierra-replace-ids = true` \
             (it does not change the Sierra program)"
        );
    }
    // The names are kept; the tool annotations are not — they carry the build machine's
    // absolute paths. Code locations are re-stated below in machine-independent form.
    let mut names_only = debug.clone();
    if let Some(o) = names_only.as_object_mut() {
        o.remove("annotations");
    }
    let (locations, files) = match parsed.annotations.get(CODE_LOCATIONS) {
        Some(a) => code_locations(a, cs_statements(&cs)?, folders, embed)?,
        None => (Value::Null, Value::Null),
    };
    Ok(json!({
        "format": FORMAT,
        "classHash": class_hash.to_hex_string(),
        "sierraProgramHash": Poseidon::hash_array(&cs).to_hex_string(),
        "compared": compared,
        "build": build,
        "functions": parsed.user_func_names.len(),
        "codeLocations": !locations.is_null(),
        "debugInfo": names_only,
        "locations": locations,
        "files": files,
    }))
}

/// How many statements the class's Sierra program has.
fn cs_statements(sierra: &[Felt]) -> Result<usize> {
    let cc = CairoLangContractClass {
        sierra_program: sierra
            .iter()
            .map(|f| cairo_lang_utils::bigint::BigUintAsHex {
                value: f.to_biguint(),
            })
            .collect(),
        sierra_program_debug_info: None,
        contract_class_version: String::new(),
        entry_points_by_type: Default::default(),
        abi: None,
    };
    Ok(cc
        .extract_sierra_program(false)
        .map_err(|e| eyre!("extract Sierra program: {e}"))?
        .program
        .statements
        .len())
}

/// The folders a build's source files are taken from: the ones the user named with a
/// label each, and the package folders in Scarb's cache. All without links.
pub struct SourceFolders {
    roots: Vec<(String, PathBuf)>,
    /// `<cache>/registry`, when there is one.
    registry: Option<PathBuf>,
}

/// A source file in one of these folders.
struct SourceFile {
    /// What a binding calls it, the same on every machine.
    name: String,
    folder: PathBuf,
    below: PathBuf,
}

impl SourceFolders {
    /// `cache` is Scarb's cache when the user named it; otherwise it is looked for where
    /// Scarb does.
    pub fn new(roots: &[(String, PathBuf)], cache: Option<&Path>) -> Result<Self> {
        let real = |dir: &Path| {
            dir.canonicalize()
                .map_err(|e| eyre!("{}: {e}", dir.display()))
        };
        let registry = match cache {
            Some(cache) => Some(real(&cache.join("registry"))?),
            None => scarb_cache().and_then(|c| c.join("registry").canonicalize().ok()),
        };
        let roots = roots
            .iter()
            .map(|(label, dir)| Ok((label.clone(), real(dir)?)))
            .collect::<Result<_>>()?;
        Ok(Self { roots, registry })
    }

    /// The source file at the build path `p`: an ordinary `.cairo` file that lies below one
    /// of these folders once links are resolved, whatever its path says. Under a `--root
    /// LABEL=DIR` it is called `LABEL/<relative>`; in Scarb's cache by the package and
    /// version it belongs to (`core@2.15.0/src/integer.cairo`,
    /// `openzeppelin_token@3.0.0/src/erc20/erc20.cairo`,
    /// `starkware-starknet-utils@8f41888/packages/…`). Any other path is refused, so nothing
    /// machine-specific reaches a published binding.
    fn find(&self, p: &str) -> Result<SourceFile> {
        let given = shown(Path::new(p));
        let real = Path::new(p)
            .canonicalize()
            .map_err(|e| eyre!("source file {given}: {e} (the build tree must still exist)"))?;
        if real.extension().is_none_or(|x| x != "cairo") || !real.is_file() {
            bail!("source file {given} is no ordinary .cairo file");
        }
        let in_root = self.roots.iter().find_map(|(label, dir)| {
            let below = real.strip_prefix(dir).ok()?;
            Some((format!("{label}/{}", below.to_str()?), dir, below))
        });
        let in_cache = || {
            let dir = self.registry.as_ref()?;
            let below = real.strip_prefix(dir).ok()?;
            Some((package_path(below.to_str()?)?, dir, below))
        };
        let Some((name, folder, below)) = in_root.or_else(in_cache) else {
            bail!(
                "source file {given} is below no --root and in no package of Scarb's cache ({}); \
                 name its folder with --root LABEL=DIR, or the cache with --scarb-cache DIR",
                match &self.registry {
                    Some(dir) => format!("looked in {}", shown(dir)),
                    None => "none was found".to_string(),
                }
            );
        };
        if !files::is_plain(&name) {
            bail!("source file {given}: a binding can't name {name:?}");
        }
        Ok(SourceFile {
            name,
            folder: folder.clone(),
            below: below.to_path_buf(),
        })
    }
}

impl SourceFile {
    fn read(&self) -> Result<Vec<u8>> {
        Folder::named(&self.folder)?.read(&self.below, files::MAX_SOURCE)
    }
}

/// Where Scarb keeps the packages it fetched: `SCARB_CACHE`, or its folder in the user's
/// cache folder.
fn scarb_cache() -> Option<PathBuf> {
    let folder = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    folder("SCARB_CACHE").or_else(|| {
        if cfg!(target_os = "macos") {
            return Some(folder("HOME")?.join("Library/Caches/com.swmansion.scarb"));
        }
        let cache = folder("XDG_CACHE_HOME").or_else(|| Some(folder("HOME")?.join(".cache")));
        Some(cache?.join("scarb"))
    })
}

/// A file below `registry/` in Scarb's cache, named by the package and version it belongs
/// to. None when it is in no package.
fn package_path(below: &str) -> Option<String> {
    if let Some(rest) = below.strip_prefix("std/") {
        // v2.15.0/core/src/x.cairo
        let mut it = rest.splitn(3, '/');
        let (v, pkg, tail) = (it.next()?, it.next()?, it.next()?);
        return Some(format!("{pkg}@{}/{tail}", v.trim_start_matches('v')));
    }
    if let Some(rest) = below.strip_prefix("src/") {
        // <registry>/<pkg>-<ver>/x.cairo
        let mut it = rest.splitn(3, '/');
        let (_, pv, tail) = (it.next()?, it.next()?, it.next()?);
        let (pkg, ver) = pv.rsplit_once('-')?;
        return Some(format!("{pkg}@{ver}/{tail}"));
    }
    // git/checkouts/<name>-<hash>/<rev>/x.cairo
    let mut it = below.strip_prefix("git/checkouts/")?.splitn(3, '/');
    let (nh, rev, tail) = (it.next()?, it.next()?, it.next()?);
    let name = nh.rsplit_once('-').map_or(nh, |(n, _)| n);
    Some(format!("{name}@{rev}/{tail}"))
}

/// Per Sierra statement, the ONE Cairo location a step there is shown at, and the files
/// those locations name.
///
/// A statement's locations are the inlining chain the compiler recorded, innermost first,
/// each flagged when it is macro-generated. The location used is the innermost one that
/// is not macro-generated — the code that actually emitted the statement — and, when
/// every entry is generated, the innermost one. A statement with no location has `null`.
///
/// With `embed`, each named file's text is carried with its sha256, read from the build
/// tree at bind time; without it only the sha256 is, and a trace positions on CASM.
fn code_locations(
    annotation: &Value,
    statements: usize,
    folders: &SourceFolders,
    embed: bool,
) -> Result<(Value, Value)> {
    let map = annotation["statements_code_locations"]
        .as_object()
        .ok_or_else(|| eyre!("{CODE_LOCATIONS}: no statements_code_locations"))?;
    let mut file_idx: BTreeMap<String, usize> = BTreeMap::new();
    let mut found: Vec<SourceFile> = vec![];
    let mut by_path: HashMap<String, usize> = HashMap::new();
    let mut out = vec![Value::Null; statements];
    for (k, entries) in map {
        let idx: usize = k.parse().map_err(|_| eyre!("statement index {k}"))?;
        if idx >= statements {
            bail!("a location for statement {idx}, past the program's {statements}");
        }
        let entries = entries.as_array().cloned().unwrap_or_default();
        let pick = entries
            .iter()
            .find(|e| e[2] == Value::Bool(false))
            .or_else(|| entries.first());
        let Some(e) = pick else { continue };
        let abs = e[0]
            .as_str()
            .ok_or_else(|| eyre!("a location without a file"))?;
        let fi = match by_path.get(abs) {
            Some(fi) => *fi,
            None => {
                let file = folders.find(abs)?;
                let n = file_idx.len();
                let fi = *file_idx.entry(file.name.clone()).or_insert(n);
                if fi == n {
                    found.push(file);
                }
                by_path.insert(abs.to_string(), fi);
                fi
            }
        };
        let start = &e[1]["start"];
        // The compiler counts lines and columns from 0.
        out[idx] = json!([
            fi,
            start["line"].as_u64().unwrap_or(0) + 1,
            start["col"].as_u64().unwrap_or(0) + 1
        ]);
    }
    if found.len() > files::MAX_SOURCES {
        bail!("the build names more than {} files", files::MAX_SOURCES);
    }
    let mut files = vec![];
    for (name, i) in &file_idx {
        let bytes = found[*i].read()?;
        let sha = sha256_hex(&bytes);
        let mut f = json!({ "index": i, "path": name, "sha256": sha });
        if embed {
            f["text"] = json!(String::from_utf8(bytes).map_err(|e| eyre!("{name}: {e}"))?);
        }
        files.push(f);
    }
    files.sort_by_key(|f| f["index"].as_u64());
    Ok((Value::Array(out), Value::Array(files)))
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

const CODE_LOCATIONS: &str = "github.com/software-mansion/cairo-coverage";

/// Every binding in a directory, by class hash. A file that is not a binding is an error:
/// a sources directory holds nothing else.
pub fn load_dir(dir: &Path) -> Result<HashMap<ClassHash, Binding>> {
    let mut out = HashMap::new();
    for e in std::fs::read_dir(dir).map_err(|e| eyre!("{}: {e}", dir.display()))? {
        let p = e?.path();
        let doc = read_json(&p)?;
        if doc["format"] != FORMAT {
            bail!("{}: not a {FORMAT} document", p.display());
        }
        let hash = |k: &str| {
            doc[k]
                .as_str()
                .and_then(|s| Felt::from_hex(s).ok())
                .ok_or_else(|| eyre!("{}: no {k}", p.display()))
        };
        let class_hash = ClassHash(hash("classHash")?);
        let mut files = vec![];
        let listed = doc["files"].as_array().map_or(&[][..], Vec::as_slice);
        if listed.len() > files::MAX_SOURCES {
            bail!(
                "{}: it names more than {} files",
                p.display(),
                files::MAX_SOURCES
            );
        }
        for f in listed {
            let path = f["path"].as_str().unwrap_or("").to_string();
            // It becomes a path below `sources/cairo`, and `bind-class` writes no other.
            if !files::is_plain(&path) {
                bail!(
                    "{}: it names the file {path:?}, which is no plain path below a folder; \
                     the binding is not used",
                    p.display()
                );
            }
            let text = f["text"].as_str().map(String::from);
            if text
                .as_ref()
                .is_some_and(|t| t.len() as u64 > files::MAX_SOURCE)
            {
                bail!(
                    "{}: the embedded {path} is larger than {} MB",
                    p.display(),
                    files::MAX_SOURCE >> 20
                );
            }
            // An embedded text is the file the build read, or it is not used.
            if let Some(t) = &text {
                if Some(sha256_hex(t.as_bytes()).as_str()) != f["sha256"].as_str() {
                    bail!(
                        "{}: the embedded {path} does not hash to its sha256",
                        p.display()
                    );
                }
            }
            files.push((path, text));
        }
        let locations = doc["locations"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|l| {
                l.as_array().map(|a| {
                    let n = |i: usize| a.get(i).and_then(|v| v.as_u64()).unwrap_or(0);
                    (n(0) as usize, n(1) as u32, n(2) as u32)
                })
            })
            .collect();
        let b = Binding {
            class_hash,
            sierra_program_hash: hash("sierraProgramHash")?,
            debug_info: serde_json::from_value(doc["debugInfo"].clone())
                .map_err(|e| eyre!("{}: debugInfo: {e}", p.display()))?,
            locations,
            files,
            doc,
        };
        out.insert(class_hash, b);
    }
    Ok(out)
}

/// Apply a binding to a class this run loaded: re-check that it is the same Sierra
/// program, then re-render every statement with the build's names and name each Cairo
/// function at the CASM offset its code starts at.
pub fn apply(rec: &mut ClassRecord, b: &Binding) -> Result<Bound> {
    if b.class_hash != rec.class_hash {
        bail!(
            "the binding is for class {}, not {}",
            b.class_hash,
            rec.class_hash
        );
    }
    let sierra = felts(&rec.raw["sierra_program"])?;
    let h = Poseidon::hash_array(&sierra);
    if h != b.sierra_program_hash {
        bail!(
            "class {}: the binding is for Sierra program {}, the chain served {}",
            rec.class_hash,
            b.sierra_program_hash.to_hex_string(),
            h.to_hex_string()
        );
    }
    let for_extraction = CairoLangContractClass {
        sierra_program: sierra
            .iter()
            .map(|f| cairo_lang_utils::bigint::BigUintAsHex {
                value: f.to_biguint(),
            })
            .collect(),
        sierra_program_debug_info: None,
        contract_class_version: String::new(),
        entry_points_by_type: Default::default(),
        abi: None,
    };
    let mut program = for_extraction
        .extract_sierra_program(false)
        .map_err(|e| eyre!("class {}: extract Sierra program: {e}", rec.class_hash))?
        .program;
    if program.statements.len() != rec.sierra_statements.len() {
        bail!(
            "class {}: {} statements in the program, {} compiled",
            rec.class_hash,
            program.statements.len(),
            rec.sierra_statements.len()
        );
    }
    b.debug_info.populate(&mut program);
    for (st, s) in rec.sierra_statements.iter_mut().zip(&program.statements) {
        st.text = s.to_string();
    }
    let mut function_at = BTreeMap::new();
    for f in &program.funcs {
        if let (Some(name), Some(st)) =
            (&f.id.debug_name, rec.sierra_statements.get(f.entry_point.0))
        {
            function_at.insert(st.start, name.to_string());
        }
    }
    let mut pc_location = HashMap::new();
    if !b.locations.is_empty() {
        if b.locations.len() != rec.sierra_statements.len() {
            bail!(
                "class {}: the binding locates {} statements, the program has {}",
                rec.class_hash,
                b.locations.len(),
                rec.sierra_statements.len()
            );
        }
        for (st, loc) in rec.sierra_statements.iter().zip(&b.locations) {
            if let Some(l) = loc {
                if b.files.get(l.0).is_some_and(|f| f.1.is_some()) {
                    for pc in st.start..st.end {
                        pc_location.insert(pc, *l);
                    }
                }
            }
        }
    }
    Ok(Bound {
        function_at,
        code_locations: !b.locations.is_empty(),
        pc_location,
        files: b.files.clone(),
        provenance: json!({
            "classHash": b.doc["classHash"],
            "compared": b.doc["compared"],
            "build": b.doc["build"],
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Folders of this test's own, with the files the paths below name.
    fn laid_out(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ct-cairo-source-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for file in [
            "w/checkout/packages/a/src/x.cairo",
            "w/checkout/packages/a/src/x.txt",
            "cache/registry/std/v2.15.0/core/src/integer.cairo",
            "cache/registry/src/scarbs.xyz-9djtpev4jug5q/openzeppelin_token-3.0.0/src/erc20/erc20.cairo",
            "cache/registry/git/checkouts/starkware-starknet-utils-co5ag083kk1bq/8f41888/packages/utils/src/errors.cairo",
            "cache/registry/other.cairo",
            "elsewhere/x.cairo",
            "elsewhere/registry/std/v2.15.0/core/src/integer.cairo",
        ] {
            let file = dir.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "fn x() {}").unwrap();
        }
        dir
    }

    #[test]
    fn a_build_path_is_named_the_same_on_every_machine() {
        let dir = laid_out("named");
        let roots = vec![("repo".to_string(), dir.join("w/checkout"))];
        let folders = SourceFolders::new(&roots, Some(&dir.join("cache"))).unwrap();
        let find = |p: &str| folders.find(dir.join(p).to_str().unwrap());
        let n = |p: &str| find(p).unwrap().name;
        assert_eq!(
            n("w/checkout/packages/a/src/x.cairo"),
            "repo/packages/a/src/x.cairo"
        );
        assert_eq!(
            n("cache/registry/std/v2.15.0/core/src/integer.cairo"),
            "core@2.15.0/src/integer.cairo"
        );
        assert_eq!(
            n("cache/registry/src/scarbs.xyz-9djtpev4jug5q/openzeppelin_token-3.0.0/src/erc20/erc20.cairo"),
            "openzeppelin_token@3.0.0/src/erc20/erc20.cairo"
        );
        assert_eq!(
            n("cache/registry/git/checkouts/starkware-starknet-utils-co5ag083kk1bq/8f41888/packages/utils/src/errors.cairo"),
            "starkware-starknet-utils@8f41888/packages/utils/src/errors.cairo"
        );
        // A path is judged by where the file is, not by what it says.
        for p in [
            "elsewhere/x.cairo",
            "elsewhere/registry/std/v2.15.0/core/src/integer.cairo",
            "w/checkout/../../elsewhere/x.cairo",
            "cache/registry/other.cairo",
        ] {
            let error = find(p).err().expect(p).to_string();
            assert!(error.contains("is below no --root"), "{error}");
        }
        let error = find("w/checkout/packages/a/src/x.txt").err().unwrap();
        assert!(error.to_string().contains("no ordinary .cairo file"));
    }
}
