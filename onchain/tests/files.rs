//! Which files the recorder reads and writes, and how large they may be: source files of a
//! build, file names in a binding and in a transcript, its own output, and the limits.
//!
//! Every test works in a folder of its own, on copies of the committed transcripts. The
//! builds and bindings are made here: a class of the chain with debug info that puts its
//! statements into a source file of the test. The node is a listener in the test itself, on
//! this computer's own address.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{fs, thread};

use serde_json::{json, Value};

const BLOCK: &str = "16664301";
const TX: &str = "0x295683d081359be8f7b3d2f7384d2e2c56bf683c14543cfb5b1f6729849c79d";
const ACCOUNT: &str = "0x36078334509b514626504edc9fb252328d1a240e4e948bef8d0c08dff45927f";
const SOURCE: &str = "fn an_ordinary_source() {}\n";
const OUTSIDE: &str = "a text outside of the folder\n";
const MB: usize = 1 << 20;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// A new folder of this test's own, without links in its path.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ct-cairo-files-it-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn put(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn recorder() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_codetracer-cairo-onchain"));
    for name in ["SCARB_CACHE", "XDG_CACHE_HOME", "HOME"] {
        c.env_remove(name);
    }
    c
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// The run ended with an error that says `what`.
fn refused(o: &Output, what: &str) {
    let err = stderr(o);
    assert!(!o.status.success(), "it ended well: {err}");
    assert!(err.contains(what), "{what:?} is not in: {err}");
}

fn succeeded(o: &Output) {
    assert!(o.status.success(), "{}", stderr(o));
}

/// Check every case, and then fail with the names of all that failed.
fn each<T: std::fmt::Debug>(cases: impl IntoIterator<Item = T>, check: impl Fn(&T)) {
    let fails =
        |case: &T| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(case))).is_err();
    let failed: Vec<T> = cases.into_iter().filter(fails).collect();
    assert!(failed.is_empty(), "FAILED CASES {failed:?}");
}

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    gz.write_all(bytes).unwrap();
    gz.finish().unwrap()
}

fn unpacked(path: &Path) -> Vec<u8> {
    let mut bytes = vec![];
    flate2::read::GzDecoder::new(fs::File::open(path).unwrap())
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

/// The same JSON, with so many spaces behind it that it is over `mb` megabytes.
fn padded(mut json: Vec<u8>, mb: usize) -> Vec<u8> {
    json.resize(mb * MB + 1, b' ');
    json
}

fn json_of(path: &Path) -> Value {
    let bytes = match path.extension().is_some_and(|x| x == "gz") {
        true => unpacked(path),
        false => fs::read(path).unwrap(),
    };
    serde_json::from_slice(&bytes).unwrap()
}

/// A copy of a committed transcript.
fn transcript(name: &str, to: &Path) -> PathBuf {
    put(
        &to.join("index.json"),
        fs::read(fixture(name).join("index.json")).unwrap(),
    );
    for e in fs::read_dir(fixture(name).join("answers")).unwrap() {
        let e = e.unwrap();
        put(
            &to.join("answers").join(e.file_name()),
            fs::read(e.path()).unwrap(),
        );
    }
    to.to_path_buf()
}

/// The file with the answer to the first request that starts with `method` and holds `part`.
fn answer_file(transcript: &Path, method: &str, part: &str) -> String {
    json_of(&transcript.join("index.json"))["answers"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.starts_with(method) && k.contains(part))
        .map(|(_, f)| f.as_str().unwrap().to_string())
        .expect("the transcript holds the request")
}

fn trace(transcript: &Path, out: &Path, sources: Option<&Path>) -> Output {
    let mut c = recorder();
    c.args(["trace-block", BLOCK, "--transcript-in"])
        .arg(transcript)
        .arg("-o")
        .arg(out);
    if let Some(dir) = sources {
        c.arg("--class-sources").arg(dir);
    }
    c.output().unwrap()
}

// ── Source files of a build ──────────────────────────────────────────────────────────

/// The account class of the transaction as the chain gives it, and as a build of it whose
/// first `statements` statements stand in the file at `source`.
fn build_in(dir: &Path, source: &Path, statements: usize) {
    let chain = fixture("mainnet-16664301");
    let file = answer_file(&chain, "starknet_getClass ", &ACCOUNT[2..]);
    let class = json_of(&chain.join("answers").join(file))["result"].clone();
    let mut built = class.clone();
    built["abi"] = serde_json::from_str(class["abi"].as_str().unwrap()).unwrap();
    let position = json!({ "line": 0, "col": 0 });
    let place = json!([source, { "start": position, "end": position }, false]);
    let places: serde_json::Map<_, _> = (0..statements)
        .map(|i| (i.to_string(), json!([place])))
        .collect();
    built["sierra_program_debug_info"] = json!({
        "type_names": [],
        "libfunc_names": [],
        "user_func_names": [[0, "own::first"]],
        "annotations": {
            "github.com/software-mansion/cairo-coverage": { "statements_code_locations": places }
        },
    });
    put(&dir.join("chain.json"), class.to_string());
    put(&dir.join("built.json"), built.to_string());
}

fn bind(dir: &Path, args: &[&str]) -> Command {
    let mut c = recorder();
    c.args(["bind-class", ACCOUNT, "--embed-sources", "--chain-class"])
        .arg(dir.join("chain.json"))
        .arg("--built")
        .arg(dir.join("built.json"))
        .arg("-o")
        .arg(dir.join("binding.json"))
        .args(args);
    c
}

/// `bind-class` with the project `dir/project` as its root.
fn bind_source(dir: &Path, source: &Path) -> Command {
    bind_statements(dir, source, 1)
}

fn bind_statements(dir: &Path, source: &Path, statements: usize) -> Command {
    build_in(dir, source, statements);
    fs::create_dir_all(dir.join("project")).unwrap();
    bind(
        dir,
        &[
            "--root",
            &format!("project={}", dir.join("project").display()),
        ],
    )
}

fn bound_file(dir: &Path) -> (String, String) {
    let doc = json_of(&dir.join("binding.json"));
    let files = doc["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let text = |k: &str| files[0][k].as_str().unwrap().to_string();
    (text("path"), text("text"))
}

/// Nothing was written, and the message names the file.
fn not_bound(dir: &Path, source: &Path, o: &Output) {
    refused(o, &format!("source file {}", source.display()));
    assert!(!dir.join("binding.json").exists());
}

#[test]
fn a_source_outside_of_the_root_is_refused_whatever_its_path_says() {
    let dir = scratch("src-outside");
    put(&dir.join("outside/x.cairo"), OUTSIDE);
    put(&dir.join("project/src/lib.cairo"), SOURCE);
    symlink(
        dir.join("outside/x.cairo"),
        dir.join("project/src/link.cairo"),
    )
    .unwrap();
    symlink(dir.join("outside"), dir.join("project/linked")).unwrap();
    let cases = ["../outside/x.cairo", "src/link.cairo", "linked/x.cairo"];
    each(cases, |below| {
        let _ = fs::remove_file(dir.join("binding.json"));
        let source = dir.join("project").join(below);
        let o = bind_source(&dir, &source).output().unwrap();
        not_bound(&dir, &source, &o);
        assert!(stderr(&o).contains("is below no --root"), "{}", stderr(&o));
    });
}

#[test]
fn a_path_that_looks_like_scarbs_cache_is_not_it() {
    let dir = scratch("src-cache-text");
    let cases = [
        "elsewhere/registry/std/v2.15.0/core/src/x.cairo",
        "elsewhere/registry/src/reg/pkg-1.0.0/src/x.cairo",
        "elsewhere/registry/git/checkouts/pkg-abc/1234/src/x.cairo",
    ];
    each(cases, |below| {
        let _ = fs::remove_file(dir.join("binding.json"));
        let source = dir.join(below);
        put(&source, OUTSIDE);
        put(
            &dir.join("cache/scarb/registry/std/v2.15.0/core/src/y.cairo"),
            SOURCE,
        );
        let mut c = bind_source(&dir, &source);
        let o = c.env("XDG_CACHE_HOME", dir.join("cache")).output().unwrap();
        not_bound(&dir, &source, &o);
        assert!(stderr(&o).contains("--scarb-cache DIR"), "{}", stderr(&o));
    });
}

#[test]
fn only_an_ordinary_cairo_file_is_a_source() {
    let dir = scratch("src-kind");
    let project = dir.join("project");
    put(&project.join("notes.txt"), OUTSIDE);
    symlink(project.join("notes.txt"), project.join("link.cairo")).unwrap();
    fs::create_dir(project.join("folder.cairo")).unwrap();
    each(["notes.txt", "link.cairo", "folder.cairo"], |name| {
        let _ = fs::remove_file(dir.join("binding.json"));
        let source = project.join(name);
        let o = bind_source(&dir, &source).output().unwrap();
        not_bound(&dir, &source, &o);
        assert!(
            stderr(&o).contains("is no ordinary .cairo file"),
            "{}",
            stderr(&o)
        );
    });
}

#[test]
fn a_source_over_its_limit_is_refused() {
    let dir = scratch("src-large");
    let source = dir.join("project/large.cairo");
    put(&source, padded(SOURCE.into(), 16));
    let o = bind_source(&dir, &source).output().unwrap();
    refused(&o, "large.cairo is larger than 16 MB");
    assert!(!dir.join("binding.json").exists());
}

/// What the reading side would refuse is not written in the first place.
#[test]
fn a_name_that_a_trace_would_refuse_is_not_bound() {
    let dir = scratch("src-name");
    each(["a\\b.cairo", "a:b.cairo", "a\nb.cairo"], |name| {
        let _ = fs::remove_file(dir.join("binding.json"));
        let source = dir.join("project").join(name);
        put(&source, SOURCE);
        let o = bind_source(&dir, &source).output().unwrap();
        refused(&o, "a binding can't name");
        assert!(!dir.join("binding.json").exists());
    });
}

/// CONTROL: the project's own file, and a package in Scarb's cache where Scarb keeps it.
#[test]
fn control_an_own_source_and_one_in_scarbs_cache_are_bound() {
    let dir = scratch("src-own");
    put(&dir.join("project/src/lib.cairo"), SOURCE);
    succeeded(
        &bind_source(&dir, &dir.join("project/src/lib.cairo"))
            .output()
            .unwrap(),
    );
    assert_eq!(
        bound_file(&dir),
        ("project/src/lib.cairo".into(), SOURCE.into())
    );
    let below = "registry/std/v2.15.0/core/src/x.cairo";
    for (name, value, cache) in [
        ("SCARB_CACHE", "one", "one"),
        ("XDG_CACHE_HOME", "two", "two/scarb"),
        #[cfg(not(target_os = "macos"))]
        ("HOME", "three", "three/.cache/scarb"),
        #[cfg(target_os = "macos")]
        ("HOME", "three", "three/Library/Caches/com.swmansion.scarb"),
    ] {
        if cfg!(target_os = "macos") && name == "XDG_CACHE_HOME" {
            continue;
        }
        let source = dir.join(cache).join(below);
        put(&source, SOURCE);
        let mut c = bind_source(&dir, &source);
        succeeded(&c.env(name, dir.join(value)).output().unwrap());
        assert_eq!(
            bound_file(&dir),
            ("core@2.15.0/src/x.cairo".into(), SOURCE.into()),
            "{name}"
        );
    }
}

#[test]
fn the_user_can_name_scarbs_cache() {
    let dir = scratch("src-named-cache");
    let source = dir.join("cache/registry/std/v2.15.0/core/src/x.cairo");
    put(&source, SOURCE);
    let mut c = bind_source(&dir, &source);
    let o = c.arg("--scarb-cache").arg(dir.join("cache")).output();
    succeeded(&o.unwrap());
    assert_eq!(bound_file(&dir).0, "core@2.15.0/src/x.cairo");
}

// ── A binding ────────────────────────────────────────────────────────────────────────

/// A binding of our own for the account class, with every statement in one source file:
/// each step of the class stands on its first line.
fn own_binding(dir: &Path) -> Value {
    let source = dir.join("project/src/lib.cairo");
    put(&source, SOURCE);
    let bound = |statements| {
        let o = bind_statements(dir, &source, statements).output().unwrap();
        succeeded(&o);
        json_of(&dir.join("binding.json"))
    };
    let statements = bound(1)["locations"].as_array().unwrap().len();
    let doc = bound(statements);
    fs::remove_file(dir.join("binding.json")).unwrap();
    doc
}

/// A folder with only that binding, its source file called `name`.
fn sources_named(dir: &Path, name: &str) -> PathBuf {
    let mut doc = own_binding(dir);
    doc["files"][0]["path"] = json!(name);
    let sources = dir.join("class-sources");
    put(&sources.join("own.json"), doc.to_string());
    sources
}

const OWN: &str = "project/src/lib.cairo";

/// CONTROL for what the next tests change: with the binding as it was made, the steps
/// stand in its source, and the source is beside the recording.
#[test]
fn control_an_own_binding_puts_steps_on_its_source() {
    let dir = scratch("binding-own");
    let out = dir.join("out");
    let sources = sources_named(&dir, OWN);
    succeeded(&trace(&fixture("mainnet-16664301"), &out, Some(&sources)));
    let report = json_of(&out.join(TX).join("report.json"));
    assert!(report["container"]["cairoSteps"].as_u64().unwrap() > 1000);
    let text = fs::read_to_string(out.join(TX).join("sources/cairo").join(OWN));
    assert_eq!(text.unwrap(), SOURCE);
}

#[test]
fn a_binding_with_a_name_that_leads_outside_is_refused_whole() {
    let dir = scratch("binding-name");
    let outside = dir.join("outside.cairo");
    let cases = [
        "../../../../outside.cairo",
        "a/../../../../../outside.cairo",
        outside.to_str().unwrap(),
        "..\\outside.cairo",
        "C:/outside.cairo",
        "a//b.cairo",
        "./a.cairo",
        "",
        &("a/".repeat(600) + "b.cairo"),
    ];
    each(cases, |name| {
        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(dir.join("out"));
        let sources = sources_named(&dir, name);
        let out = dir.join("out");
        let o = trace(&fixture("mainnet-16664301"), &out, Some(&sources));
        assert!(!outside.exists(), "{name:?} was written outside");
        refused(&o, "the binding is not used");
        assert!(!out.join(TX).exists());
    });
}

#[test]
fn a_binding_over_a_limit_is_refused() {
    let dir = scratch("binding-limits");
    let sources = dir.join("class-sources");
    let own = own_binding(&dir);
    let plain = own.to_string().into_bytes();
    let mut large = own.clone();
    let text = " ".repeat(16 * MB + 1);
    let sum = sha256(text.as_bytes());
    let file = json!({ "index": 1, "path": "large.cairo", "sha256": sum, "text": text });
    large["files"].as_array_mut().unwrap().push(file);
    let mut many = own.clone();
    let files = many["files"].as_array_mut().unwrap();
    for n in files.len()..=10_000 {
        files.push(json!({ "index": n, "path": format!("f{n}.cairo"), "sha256": "" }));
    }
    let cases = [
        (
            "own.json.gz is larger than 256 MB",
            gz(&padded(plain.clone(), 256)),
        ),
        ("own.json is larger than 256 MB", padded(plain, 256)),
        (
            "the embedded large.cairo is larger than 16 MB",
            large.to_string().into(),
        ),
        ("more than 10000 files", many.to_string().into()),
    ];
    each(0..cases.len(), |i| {
        let (what, bytes) = &cases[*i];
        let name = if what.contains(".gz") {
            "own.json.gz"
        } else {
            "own.json"
        };
        let _ = fs::remove_dir_all(&sources);
        put(&sources.join(name), bytes);
        let (chain, out) = (fixture("mainnet-16664301"), dir.join("out"));
        refused(&trace(&chain, &out, Some(&sources)), what);
    });
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ── Output ───────────────────────────────────────────────────────────────────────────

/// Every file below `dir`, by its path there.
fn files_below(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for e in fs::read_dir(folder).unwrap() {
            let path = e.unwrap().path();
            let kind = fs::symlink_metadata(&path).unwrap();
            if kind.is_dir() {
                folders.push(path);
            } else {
                assert!(kind.is_file(), "{} is a link", path.display());
                let below = path.strip_prefix(dir).unwrap().to_path_buf();
                found.insert(below, fs::read(&path).unwrap());
            }
        }
    }
    found
}

#[test]
fn a_link_in_place_of_an_output_file_is_replaced() {
    let dir = scratch("out-links");
    let (plain, out, outside) = (dir.join("plain"), dir.join("out"), dir.join("outside"));
    let sources = sources_named(&dir, OWN);
    let run = |out: &Path| {
        succeeded(&trace(&fixture("mainnet-16664301"), out, Some(&sources)));
        files_below(out)
    };
    let want = run(&plain);
    for kind in [
        "block.json",
        "report.json",
        "step-pcs.json",
        ".casm",
        ".cairo",
        ".ct",
    ] {
        let any = |p: &PathBuf| p.to_str().unwrap().ends_with(kind);
        assert!(want.keys().any(any), "no {kind}");
    }
    for (i, below) in want.keys().enumerate() {
        put(&outside.join(i.to_string()), OUTSIDE);
        fs::create_dir_all(out.join(below).parent().unwrap()).unwrap();
        // Every other one leads to a file that isn't there.
        let to = ["there", "gone"][i % 2];
        let to = match to {
            "there" => outside.join(i.to_string()),
            _ => outside.join(format!("gone-{i}")),
        };
        symlink(to, out.join(below)).unwrap();
    }
    succeeded(&trace(&fixture("mainnet-16664301"), &out, Some(&sources)));
    each(want.keys().enumerate(), |(i, name)| {
        let to = outside.join(i.to_string());
        assert_eq!(fs::read_to_string(to).unwrap(), OUTSIDE, "{name:?}");
        assert!(!outside.join(format!("gone-{i}")).exists(), "{name:?}");
        assert!(fs::symlink_metadata(out.join(name)).unwrap().is_file());
        // `block.json` holds how long the run took.
        if *name != Path::new("block.json") {
            assert_eq!(&fs::read(out.join(name)).unwrap(), &want[*name], "{name:?}");
        }
    });
    assert!(files_below(&out).keys().eq(want.keys()));
}

#[test]
fn a_linked_folder_below_the_output_folder_is_refused() {
    let dir = scratch("out-folders");
    let outside = dir.join("outside");
    fs::create_dir(&outside).unwrap();
    let sources = sources_named(&dir, OWN);
    let cases = [
        TX.to_string(),
        format!("{TX}/sources"),
        format!("{TX}/sources/cairo"),
    ];
    each(cases, |below| {
        fs::remove_dir_all(&outside).unwrap();
        fs::create_dir(&outside).unwrap();
        let out = dir.join("out");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(out.join(below).parent().unwrap()).unwrap();
        symlink(&outside, out.join(below)).unwrap();
        let o = trace(&fixture("mainnet-16664301"), &out, Some(&sources));
        assert!(
            files_below(&outside).is_empty(),
            "{below}: written through the link"
        );
        refused(&o, "is a link");
    });
    fs::remove_dir_all(&outside).unwrap();
    fs::create_dir(&outside).unwrap();
    // The folder the user names may be one.
    symlink(&outside, dir.join("named")).unwrap();
    succeeded(&trace(
        &fixture("mainnet-16664301"),
        &dir.join("named"),
        None,
    ));
    assert!(outside.join("block.json").is_file());
}

#[test]
fn a_replaced_output_file_keeps_its_rights() {
    let dir = scratch("out-rights");
    let out = dir.join("out");
    succeeded(&trace(&fixture("mainnet-16664301"), &out, None));
    let ct = format!("{TX}/starknet-{BLOCK}-{TX}.ct");
    let report = format!("{TX}/report.json");
    let names = ["block.json", report.as_str(), ct.as_str()];
    for name in names {
        fs::set_permissions(out.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        // What has a second name keeps its content under it.
        let other = dir.join(Path::new(name).file_name().unwrap());
        fs::hard_link(out.join(name), &other).unwrap();
        fs::write(other, OUTSIDE).unwrap();
    }
    succeeded(&trace(&fixture("mainnet-16664301"), &out, None));
    each(names, |name| {
        let other = dir.join(Path::new(name).file_name().unwrap());
        assert_eq!(fs::read_to_string(other).unwrap(), OUTSIDE, "{name}");
        let rights = fs::metadata(out.join(name)).unwrap().permissions().mode();
        assert_eq!(rights & 0o777, 0o600, "{name}");
    });
}

#[test]
fn a_link_in_place_of_a_binding_is_replaced() {
    let dir = scratch("out-binding");
    let source = dir.join("project/src/lib.cairo");
    put(&source, SOURCE);
    put(&dir.join("outside"), OUTSIDE);
    symlink(dir.join("outside"), dir.join("binding.json")).unwrap();
    succeeded(&bind_source(&dir, &source).output().unwrap());
    assert_eq!(fs::read_to_string(dir.join("outside")).unwrap(), OUTSIDE);
    assert_eq!(bound_file(&dir).1, SOURCE);
}

#[test]
fn a_link_in_place_of_a_list_of_blocks_is_replaced() {
    let dir = scratch("out-list");
    let listed = dir.join("listed.json");
    put(&dir.join("outside"), OUTSIDE);
    symlink(dir.join("outside"), &listed).unwrap();
    let o = recorder()
        .args(["enumerate", "16664296", "16664297", "--transcript-in"])
        .arg(fixture("enumerate-16664296"))
        .arg("-o")
        .arg(&listed)
        .output()
        .unwrap();
    succeeded(&o);
    assert_eq!(fs::read_to_string(dir.join("outside")).unwrap(), OUTSIDE);
    assert!(json_of(&listed)["agree"].as_bool().unwrap());
}

#[test]
fn a_transaction_hash_is_a_hexadecimal_number() {
    each(
        ["../../outside", "0x../outside", "outside", "0x", ""],
        |hash| {
            let dir = scratch("tx-hash");
            let t = transcript("mainnet-16664301", &dir.join("transcript"));
            for e in fs::read_dir(t.join("answers")).unwrap() {
                let path = e.unwrap().path();
                let text = String::from_utf8(unpacked(&path)).unwrap();
                if text.contains(TX) {
                    put(&path, gz(text.replace(TX, hash).as_bytes()));
                }
            }
            let o = trace(&t, &dir.join("out/below"), None);
            refused(&o, "is no hexadecimal number");
            assert!(!dir.join("outside").exists() && !dir.join("out").exists());
        },
    );
}

/// `voyager-class-source.sh` with a stand-in for the provider, which is paid and needs a
/// key: the test is about what the script does with the answer.
#[cfg(target_os = "linux")]
#[test]
fn a_fetched_class_source_is_new_files() {
    let dir = scratch("fetched");
    let tools = dir.join("tools");
    let curl =
        "#!/bin/sh\ncat > /dev/null\nwhile [ $# -gt 0 ]; do [ \"$1\" = -D ] && h=$2; shift; done\n\
                echo 'HTTP/2 200' > \"$h\"\necho '{}'\n";
    for (name, text) in [("curl", curl), ("python3", "#!/bin/sh\necho 192.0.2.1\n")] {
        put(&tools.join(name), text);
        fs::set_permissions(tools.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (out, outside) = (dir.join("out"), dir.join("outside"));
    put(&outside.join("sum"), OUTSIDE);
    fs::create_dir(&out).unwrap();
    symlink(&outside, out.join("0x1.voyager.json")).unwrap();
    symlink(outside.join("sum"), out.join("0x1.voyager.json.sha256")).unwrap();
    let path = std::env::var("PATH").unwrap();
    let o = Command::new("bash")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("voyager-class-source.sh"))
        .args([out.to_str().unwrap(), "0x1"])
        .env("PATH", format!("{}:{path}", tools.display()))
        .env("VOYAGER_API_KEY", "none")
        .output()
        .unwrap();
    succeeded(&o);
    let untouched = BTreeMap::from([(PathBuf::from("sum"), OUTSIDE.into())]);
    assert_eq!(files_below(&outside), untouched);
    let sum = format!("{}  0x1.voyager.json\n", sha256(b"{}\n"));
    let want = BTreeMap::from([
        (PathBuf::from("0x1.voyager.json"), b"{}\n".to_vec()),
        (PathBuf::from("0x1.voyager.json.sha256"), sum.into_bytes()),
    ]);
    assert_eq!(files_below(&out), want);
}

// ── A transcript and a node ──────────────────────────────────────────────────────────

#[test]
fn an_answers_file_stays_in_its_folder() {
    let dir = scratch("t-names");
    let run = |t: &Path| trace(t, &dir.join("out"), None);
    let moved = |name: &str, how: &dyn Fn(&Path, &Path) -> String| {
        let t = transcript("mainnet-16664301", &dir.join(name));
        let file = answer_file(&t, "starknet_getBlockWithReceipts", "");
        let outside = dir.join("outside.json.gz");
        fs::rename(t.join("answers").join(&file), &outside).unwrap();
        let named = how(&t, &outside);
        let index = fs::read_to_string(t.join("index.json")).unwrap();
        let index = index.replace(&format!("\"{file}\""), &json!(named).to_string());
        put(&t.join("index.json"), index);
        t
    };
    each(["up", "absolute", "link"], |case| {
        let t = moved(case, &|t, o| match *case {
            "up" => "../../outside.json.gz".into(),
            "absolute" => o.to_str().unwrap().into(),
            _ => {
                symlink(o, t.join("answers/link.json.gz")).unwrap();
                "link.json.gz".into()
            }
        });
        let what = match *case {
            "link" => "answers/link.json.gz is a link",
            _ => "no plain file name",
        };
        refused(&run(&t), what);
    });
    // CONTROL: the same answer under a new name in the folder itself.
    let t = moved("renamed", &|t, o| {
        fs::copy(o, t.join("answers/renamed.json.gz")).unwrap();
        "renamed.json.gz".into()
    });
    succeeded(&run(&t));
}

#[test]
fn an_answer_over_its_limit_is_refused() {
    let dir = scratch("t-answer-limit");
    let t = transcript("mainnet-16664301", &dir.join("answer"));
    let file = answer_file(&t, "starknet_specVersion", "");
    let path = t.join("answers").join(&file);
    let large = gz(&padded(unpacked(&path), 256));
    assert!((large.len()) < 4 * MB, "{}", large.len());
    put(&path, large);
    let o = trace(&t, &dir.join("out"), None);
    refused(&o, &format!("answer {file} is larger than 256 MB"));
}

#[test]
fn a_transcripts_index_over_its_limit_is_refused() {
    let dir = scratch("t-index-limit");
    let t = transcript("mainnet-16664301", &dir.join("index"));
    let index = t.join("index.json");
    put(&index, padded(fs::read(&index).unwrap(), 64));
    let o = trace(&t, &dir.join("out"), None);
    refused(&o, "index.json is larger than 64 MB");
}

#[test]
fn a_cairo_0_program_over_its_limit_is_refused() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let dir = scratch("cairo0");
    let t = transcript("mainnet-800008", &dir.join("transcript"));
    let mut changed = 0;
    for e in fs::read_dir(t.join("answers")).unwrap() {
        let path = e.unwrap().path();
        let mut answer = json_of(&path);
        let Some(program) = answer["result"]["program"].as_str() else {
            continue;
        };
        let packed = dir.join("program.gz");
        put(&packed, STANDARD.decode(program).unwrap());
        let large = gz(&padded(unpacked(&packed), 64));
        answer["result"]["program"] = json!(STANDARD.encode(large));
        put(&path, gz(answer.to_string().as_bytes()));
        changed += 1;
    }
    assert!(changed > 0, "the block runs a Cairo 0 class");
    let o = recorder()
        .args(["trace-block", "800008", "--transcript-in"])
        .arg(&t)
        .arg("-o")
        .arg(dir.join("out"))
        .output()
        .unwrap();
    // As for any class that can't be read, the transaction is refused and the report says why.
    succeeded(&o);
    let report = json_of(&dir.join("out/block.json")).to_string();
    assert!(
        report.contains("the program of class") && report.contains("is larger than 64 MB"),
        "{report:.2000}"
    );
}

/// A node that answers each of `answers.len()` requests, one after the other.
fn node(answers: Vec<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = thread::spawn(move || {
        for answer in answers {
            let (stream, _) = listener.accept().unwrap();
            let mut request = BufReader::new(stream);
            let (mut line, mut length) = (String::new(), 0);
            loop {
                line.clear();
                request.read_line(&mut line).unwrap();
                let lower = line.to_lowercase();
                if let Some(n) = lower.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            request.read_exact(&mut vec![0; length]).unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            );
            let mut stream = request.into_inner();
            // The recorder may stop reading.
            let _ = stream
                .write_all(head.as_bytes())
                .and(stream.write_all(&answer));
        }
    });
    (url, served)
}

fn block_answers() -> Vec<Vec<u8>> {
    let block =
        json!({ "transactions": ["0x1"], "block_hash": "0x2", "starknet_version": "0.14.4" });
    let answer = |result: Value| json!({ "jsonrpc": "2.0", "id": 1, "result": result }).to_string();
    vec![answer(block).into(), answer(json!(1)).into()]
}

fn enumerate_from(url: &str, dir: &Path) -> Output {
    recorder()
        .args(["enumerate", "1", "1", "--rpc-url", url, "-o"])
        .arg(dir.join("listed.json"))
        .arg("--transcript-out")
        .arg(dir.join("transcript"))
        .output()
        .unwrap()
}

#[test]
fn a_nodes_answer_over_its_limit_is_refused() {
    let dir = scratch("node-limit");
    let mut answers = block_answers();
    let last = answers.pop().unwrap();
    answers.push(padded(last, 256));
    let (url, served) = node(answers);
    let o = enumerate_from(&url, &dir);
    refused(
        &o,
        "the answer to starknet_getBlockTransactionCount is larger than 256 MB",
    );
    served.join().unwrap();
}

#[test]
fn a_written_transcript_is_new_files() {
    let dir = scratch("t-written");
    put(&dir.join("outside"), OUTSIDE);
    let t = dir.join("transcript");
    fs::create_dir_all(t.join("answers")).unwrap();
    for name in ["index.json", "answers/00000.json.gz"] {
        symlink(dir.join("outside"), t.join(name)).unwrap();
    }
    let (url, served) = node(block_answers());
    succeeded(&enumerate_from(&url, &dir));
    served.join().unwrap();
    each(["index.json", "answers/00000.json.gz"], |name| {
        assert!(fs::symlink_metadata(t.join(name)).unwrap().is_file());
    });
    assert_eq!(fs::read_to_string(dir.join("outside")).unwrap(), OUTSIDE);
    assert_eq!(files_below(&t).len(), 3);
}

#[test]
fn a_linked_answers_folder_is_refused() {
    let dir = scratch("t-linked");
    let t = dir.join("transcript");
    fs::create_dir(&t).unwrap();
    fs::create_dir(dir.join("linked")).unwrap();
    symlink(dir.join("linked"), t.join("answers")).unwrap();
    let (url, served) = node(block_answers());
    let o = enumerate_from(&url, &dir);
    served.join().unwrap();
    assert!(files_below(&dir.join("linked")).is_empty());
    refused(&o, "answers is a link");
}
