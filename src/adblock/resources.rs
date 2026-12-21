//! uBlock Origin's resources: the scriptlets that `##+js(...)` filters
//! inject, and the harmless stand-ins that `$redirect` filters load instead
//! of a blocked script or image.
//!
//! They come from uBO's latest release. The redirect resources are plain
//! files, which adblock-rust reads itself. The scriptlets are ES modules that
//! register functions; they are rewritten into plain scripts here, run in
//! JavaScriptCore, and the registered functions' source becomes the
//! resources, as Brave does with Node.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use adblock::resources::{MimeType, PermissionMask, Resource, ResourceType};
use regex::Regex;
use webkit6::javascriptcore as jsc;

/// The permission bit of scriptlets uBO only lets trusted lists use, such as
/// ones that set cookies or rewrite responses. Lists get it in
/// [`super::convert::trusted`].
pub const TRUSTED: PermissionMask = PermissionMask::from_bits(1);

/// The parts of uBO's source tree that resources are made from.
const WANTED: &[&str] = &["src/js/", "src/web_accessible_resources/"];

/// Unpacks the parts of a uBO source tarball (`.tar.gz`) that resources are
/// made from into `dir`, replacing what was there.
pub fn unpack(tarball: &[u8], dir: &Path) -> Result<(), String> {
    let partial = dir.with_extension("part");
    let _ = std::fs::remove_dir_all(&partial);
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
    let entries = archive.entries().map_err(|e| e.to_string())?;
    for entry in entries {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?.into_owned();
        // Paths start with the tarball's top folder, `uBlock-<version>/`.
        let inner: PathBuf = path.components().skip(1).collect();
        let wanted = WANTED.iter().any(|w| inner.starts_with(w));
        let safe = inner
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        if !wanted || !safe || !entry.header().entry_type().is_file() {
            continue;
        }
        let target = partial.join(&inner);
        std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
        let mut body = Vec::new();
        entry.read_to_end(&mut body).map_err(|e| e.to_string())?;
        std::fs::write(&target, body).map_err(|e| e.to_string())?;
    }
    if !partial.join("src/js/resources/scriptlets.js").exists() {
        let _ = std::fs::remove_dir_all(&partial);
        return Err("the uBlock Origin release has no src/js/resources/scriptlets.js".to_owned());
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::rename(&partial, dir).map_err(|e| e.to_string())
}

/// The resources in an unpacked uBO source tree.
pub fn assemble(dir: &Path) -> Result<Vec<Resource>, String> {
    let src = dir.join("src");
    // adblock-rust panics on files it doesn't understand.
    let mut resources = std::panic::catch_unwind(|| {
        adblock::resources::resource_assembler::assemble_web_accessible_resources(
            &src.join("web_accessible_resources"),
            &src.join("js/redirect-resources.js"),
        )
    })
    .map_err(|_| "can't read uBlock Origin's redirect resources".to_owned())?;
    resources.extend(scriptlets(&src.join("js/resources/scriptlets.js"))?);
    Ok(resources)
}

/// What uBO registers for each scriptlet, as the bundle reports it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Scriptlet {
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
    /// The function's source.
    #[serde(rename = "fn")]
    function: String,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    requires_trust: bool,
}

/// Runs uBO's scriptlet modules, starting at `entry`, and returns the
/// scriptlets they register.
fn scriptlets(entry: &Path) -> Result<Vec<Resource>, String> {
    let bundle = bundle(entry)?;
    let context = jsc::Context::new();
    let result = context.evaluate(&format!(
        "{bundle}
        JSON.stringify(__import({entry:?}).builtinScriptlets.map(s => ({{
            name: s.name,
            aliases: s.aliases,
            fn: s.fn.toString(),
            dependencies: s.dependencies,
            requiresTrust: s.requiresTrust,
        }})))",
        entry = module_key(entry),
    ));
    if let Some(exception) = context.exception() {
        return Err(format!(
            "uBlock Origin's scriptlets failed: {}",
            exception.to_str()
        ));
    }
    let json = result.map(|v| v.to_str().to_string()).unwrap_or_default();
    let scriptlets: Vec<Scriptlet> =
        serde_json::from_str(&json).map_err(|e| format!("uBlock Origin's scriptlets: {e}"))?;
    use base64::Engine as _;
    Ok(scriptlets
        .into_iter()
        .map(|s| Resource {
            name: s.name,
            aliases: s.aliases,
            kind: ResourceType::Mime(MimeType::ApplicationJavascript),
            content: base64::engine::general_purpose::STANDARD.encode(s.function),
            dependencies: s.dependencies,
            permission: if s.requires_trust {
                TRUSTED
            } else {
                PermissionMask::default()
            },
        })
        .collect())
}

fn module_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

static IMPORT_NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^import\s*\{([^}]*)\}\s*from\s*['"]([^'"]+)['"]\s*;?"#).unwrap()
});
static IMPORT_BARE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?m)^import\s*['"]([^'"]+)['"]\s*;?"#).unwrap());
static IMPORT_NAMESPACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^import\s*\*\s*as\s+([\w$]+)\s+from\s*['"]([^'"]+)['"]\s*;?"#).unwrap()
});
static IMPORT_DEFAULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^import\s+([\w$]+)\s+from\s*['"]([^'"]+)['"]\s*;?"#).unwrap()
});
static EXPORT_DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^export\s+((?:async\s+)?function\*?|const|let|var|class)\s+([\w$]+)").unwrap()
});
static EXPORT_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^export\s*\{([^}]*)\}\s*;?").unwrap());
static EXPORT_DEFAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^export\s+default\s+").unwrap());
static LEFTOVER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(import|export)\b.*").unwrap());

/// Rewrites the ES module at `entry` and the modules it imports into one
/// plain script. Each module becomes a function that returns its exports and
/// is run once, on its first import, so modules run in the same order as
/// they would as ES modules. `__import(path)` returns a module's exports.
fn bundle(entry: &Path) -> Result<String, String> {
    let mut modules = HashMap::new();
    let mut pending = vec![entry.to_path_buf()];
    while let Some(path) = pending.pop() {
        let key = module_key(&path);
        if modules.contains_key(&key) {
            continue;
        }
        let source = std::fs::read_to_string(&path)
            .map_err(|e| format!("can't read {}: {e}", path.display()))?;
        let (script, imports) = rewrite(&path, &source)?;
        pending.extend(imports);
        modules.insert(key, script);
    }
    let mut bundle = String::from(
        "const __modules = {}, __exports = {};
        function __import(key) {
            if (!(key in __exports)) {
                __exports[key] = {};
                __modules[key](__exports[key]);
            }
            return __exports[key];
        }\n",
    );
    for (key, script) in modules {
        bundle.push_str(&format!(
            "__modules[{key:?}] = function (__module) {{\n{script}\n}};\n"
        ));
    }
    Ok(bundle)
}

/// One module as a function body that fills in `__module`, and the paths of
/// the modules it imports.
fn rewrite(path: &Path, source: &str) -> Result<(String, Vec<PathBuf>), String> {
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut imports = Vec::new();
    let mut resolve = |specifier: &str| -> Result<String, String> {
        if !specifier.starts_with("./") && !specifier.starts_with("../") {
            return Err(format!(
                "{}: can't import `{specifier}`, only relative paths",
                path.display()
            ));
        }
        let resolved = normalize(&dir.join(specifier));
        let key = module_key(&resolved);
        imports.push(resolved);
        Ok(key)
    };
    let mut error = None;
    let mut fail = |e: String| {
        error.get_or_insert(e);
        String::new()
    };

    let source = IMPORT_NAMED.replace_all(source, |c: &regex::Captures| {
        match resolve(&c[2]) {
            Ok(key) => {
                // `a as b` becomes the destructuring `a: b`.
                let names = c[1].replace(" as ", ": ");
                format!("const {{{names}}} = __import({key:?});")
            }
            Err(e) => fail(e),
        }
    });
    let source =
        IMPORT_NAMESPACE.replace_all(&source, |c: &regex::Captures| match resolve(&c[2]) {
            Ok(key) => format!("const {} = __import({key:?});", &c[1]),
            Err(e) => fail(e),
        });
    let source = IMPORT_DEFAULT.replace_all(&source, |c: &regex::Captures| match resolve(&c[2]) {
        Ok(key) => format!("const {} = __import({key:?}).default;", &c[1]),
        Err(e) => fail(e),
    });
    let source = IMPORT_BARE.replace_all(&source, |c: &regex::Captures| match resolve(&c[1]) {
        Ok(key) => format!("__import({key:?});"),
        Err(e) => fail(e),
    });

    // Exports are copied to `__module` at the end, when every declaration has
    // run. Functions are hoisted, so they are also exported at the start, for
    // modules that import this one back before it finishes.
    let mut exported = Vec::new();
    let mut hoisted = Vec::new();
    let source = EXPORT_DECLARATION.replace_all(&source, |c: &regex::Captures| {
        exported.push((c[2].to_owned(), c[2].to_owned()));
        if c[1].contains("function") {
            hoisted.push(c[2].to_owned());
        }
        format!("{} {}", &c[1], &c[2])
    });
    let source = EXPORT_LIST.replace_all(&source, |c: &regex::Captures| {
        for item in c[1].split(',').map(str::trim).filter(|i| !i.is_empty()) {
            let (local, name) = item.split_once(" as ").unwrap_or((item, item));
            exported.push((local.trim().to_owned(), name.trim().to_owned()));
        }
        String::new()
    });
    let source = EXPORT_DEFAULT.replace_all(&source, "__module.default = ");
    if let Some(e) = error {
        return Err(e);
    }
    if let Some(leftover) = LEFTOVER.find(&source) {
        return Err(format!(
            "{}: can't rewrite `{}`",
            path.display(),
            leftover.as_str()
        ));
    }

    let mut script = String::new();
    for name in &hoisted {
        script.push_str(&format!("__module.{name} = {name};\n"));
    }
    script.push_str(&source);
    script.push('\n');
    for (local, name) in &exported {
        script.push_str(&format!("__module.{name} = {local};\n"));
    }
    Ok((script, imports))
}

/// `path` without `.` and `..` components.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_modules() {
        let dir = std::env::temp_dir().join(format!("uberweb-bundle-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(
            dir.join("sub/main.js"),
            "import { twice as double, list } from './util.js';\n\
             import * as all from '../top.js';\n\
             import './side.js';\n\
             export const result = [double(2), list.length, all.top, globalThis.side];\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("sub/util.js"),
            "export function twice(x) { return 2 * x; }\n\
             const list = [1, 2, 3];\n\
             export { list };\n",
        )
        .unwrap();
        std::fs::write(dir.join("top.js"), "export const top = 'top';\n").unwrap();
        std::fs::write(dir.join("sub/side.js"), "globalThis.side = 'side';\n").unwrap();

        let entry = dir.join("sub/main.js");
        let context = jsc::Context::new();
        let value = context
            .evaluate(&format!(
                "{}\nJSON.stringify(__import({:?}).result)",
                bundle(&entry).unwrap(),
                module_key(&entry)
            ))
            .unwrap();
        assert!(context.exception().is_none());
        assert_eq!(value.to_str(), r#"[4,3,"top","side"]"#);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unpacks_releases() {
        let mut tarball = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut add = |path: &str, body: &str| {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tarball
                .append_data(&mut header, path, body.as_bytes())
                .unwrap();
        };
        add("uBlock-1.0/src/js/resources/scriptlets.js", "scriptlets");
        add("uBlock-1.0/src/web_accessible_resources/noop.js", "noop");
        add("uBlock-1.0/README.md", "not wanted");
        let tarball = tarball.into_inner().unwrap().finish().unwrap();

        let dir = std::env::temp_dir().join(format!("uberweb-unpack-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("old")).unwrap();
        unpack(&tarball, &dir).unwrap();
        let read = |p: &str| std::fs::read_to_string(dir.join(p)).ok();
        assert_eq!(
            read("src/js/resources/scriptlets.js").as_deref(),
            Some("scriptlets")
        );
        assert_eq!(
            read("src/web_accessible_resources/noop.js").as_deref(),
            Some("noop")
        );
        assert!(!dir.join("README.md").exists());
        assert!(!dir.join("old").exists());
        assert!(unpack(b"not a tarball", &dir).is_err());
        // A failed unpack keeps the release that was there.
        assert!(read("src/js/resources/scriptlets.js").is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore]
    fn unpacks_real_release() {
        let tarball = std::fs::read(std::env::var("UBO_TARBALL").unwrap()).unwrap();
        let dir = std::env::temp_dir().join(format!("uberweb-ubo-{}", std::process::id()));
        unpack(&tarball, &dir).unwrap();
        let resources = assemble(&dir).unwrap();
        assert!(resources.len() > 100, "{}", resources.len());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_what_it_cant_rewrite() {
        let path = Path::new("/x/m.js");
        assert!(rewrite(path, "import { a } from 'pkg';").is_err());
        assert!(rewrite(path, "export * from './b.js';").is_err());
    }
}
