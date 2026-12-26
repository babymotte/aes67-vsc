/*
 *  Copyright (C) 2026 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! Collects the licences of the third party crates an application is built from. To be called from
//! the application's build script.
//!
//! A crate without a licence file at the top of its package gets the text in `licenses/<crate>.txt`
//! if there is one, otherwise the standard text of Apache-2.0 if it can be used under that licence.
//! Apache-2.0 has no crate specific parts, unlike licences with a copyright line. If neither
//! applies, the build fails: add the text from the crate's repository to `licenses` then.

use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    env,
    error::Error,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The files [`generate`] writes to the build script's `OUT_DIR`.
const LIBRARIES_FILE: &str = "libraries.json";
const TEXTS_FILE: &str = "license-texts.json";
const STD_LICENSES_FILE: &str = "std-licenses.html.gz";

/// Where the management agent serves the contents of [`STD_LICENSES_FILE`].
const STD_LICENSES_URL: &str = "/api/v1/backend/std-licenses";

/// Texts for crates that are published without theirs.
const FALLBACKS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/licenses");
const APACHE_2_0: &str = include_str!("../licenses/Apache-2.0.txt");

/// How the names of files with licence texts and copyright notices start, in lower case.
const LICENSE_FILE_PREFIXES: [&str; 6] = [
    "license",
    "licence",
    "unlicense",
    "copying",
    "copyright",
    "notice",
];

/// Directories whose contents do not end up in the application.
const SKIPPED_DIRS: [&str; 3] = ["tests", "benches", "examples"];

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Library {
    name: String,
    version: String,
    license: Option<String>,
    url: String,
    texts: Vec<LicenseFile>,
    /// A page with the licence texts, for libraries that come with one instead of `texts`.
    #[serde(rename = "textsUrl", skip_serializing_if = "Option::is_none")]
    texts_url: Option<&'static str>,
}

/// A file with a licence text or notice in a library's package.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct LicenseFile {
    /// Relative to the package.
    file: String,
    /// The index of its contents in the list of texts.
    text: usize,
}

/// Licence texts, each of them only once: most packages contain the same ones.
#[derive(Default)]
struct Texts {
    texts: Vec<String>,
    /// The index of each text by its words, as copies often differ in line breaks only.
    indices: HashMap<String, usize>,
}

impl Texts {
    fn add(&mut self, text: &str) -> usize {
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        *self.indices.entry(words).or_insert_with(|| {
            self.texts.push(text.replace("\r\n", "\n"));
            self.texts.len() - 1
        })
    }
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolve,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    license: Option<String>,
    license_file: Option<PathBuf>,
    repository: Option<String>,
    /// `None` for the crates of this workspace.
    source: Option<String>,
    manifest_path: PathBuf,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    pkg: String,
    dep_kinds: Vec<DependencyKind>,
}

#[derive(Deserialize)]
struct DependencyKind {
    /// `None` for normal dependencies, otherwise `dev` or `build`.
    kind: Option<String>,
}

/// Writes the third party crates that the package being built depends on for its target, without
/// build and dev dependencies, to `libraries.json` in `OUT_DIR`: a JSON array of objects with
/// `name`, `version`, `license`, `url` and `texts`, the licence files in the crate's package. Their
/// contents are in `license-texts.json`, a JSON array of strings.
///
/// The Rust standard library is the first entry. The page with its notices, which it refers to with
/// `textsUrl`, is written to `std-licenses.html.gz`. That file is empty if the toolchain comes
/// without the page.
///
/// Fails if there is no licence text for a crate.
pub fn generate() -> Result<()> {
    let manifest_path = Path::new(&env::var("CARGO_MANIFEST_DIR")?).join("Cargo.toml");

    let output = Command::new(env::var("CARGO")?)
        .args(["metadata", "--format-version", "1", "--locked"])
        .args(["--filter-platform", &env::var("TARGET")?])
        .arg("--manifest-path")
        .arg(&manifest_path)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let metadata: Metadata = serde_json::from_slice(&output.stdout)?;

    let lock_file = metadata.workspace_root.join("Cargo.lock");
    println!("cargo::rerun-if-changed={}", lock_file.display());
    println!("cargo::rerun-if-changed={FALLBACKS_DIR}");
    for package in metadata.packages.iter().filter(|it| it.source.is_none()) {
        println!(
            "cargo::rerun-if-changed={}",
            package.manifest_path.display()
        );
    }

    let root = metadata
        .packages
        .iter()
        .find(|it| it.manifest_path == manifest_path)
        .ok_or("the package being built is missing in the cargo metadata")?;
    let mut texts = Texts::default();
    let mut libraries = libraries(&metadata, &root.id, &mut texts)?;

    let missing: Vec<String> = libraries
        .iter()
        .filter(|it| it.texts.is_empty())
        .map(|it| format!("{} {} ({})", it.name, it.version, it.url))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "no licence text found for {}; add it as {FALLBACKS_DIR}/<crate>.txt",
            missing.join(", ")
        )
        .into());
    }

    let std_licenses = std_licenses()?;
    libraries.insert(0, std_library(std_licenses.is_some(), &mut texts)?);

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    fs::write(
        out_dir.join(STD_LICENSES_FILE),
        std_licenses
            .map(|it| gzip(&it))
            .transpose()?
            .unwrap_or_default(),
    )?;
    fs::write(
        out_dir.join(LIBRARIES_FILE),
        serde_json::to_string(&libraries)?,
    )?;
    fs::write(
        out_dir.join(TEXTS_FILE),
        serde_json::to_string(&texts.texts)?,
    )?;

    Ok(())
}

fn rustc(args: &[&str]) -> Result<String> {
    let output = Command::new(env::var("RUSTC")?).args(args).output()?;
    if !output.status.success() {
        return Err(format!("rustc {} failed", args.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The page with the notices of the standard library and the crates it is built from, if the
/// toolchain comes with it.
fn std_licenses() -> Result<Option<Vec<u8>>> {
    let sysroot = rustc(&["--print", "sysroot"])?;
    let path = Path::new(sysroot.trim()).join("share/doc/rust/COPYRIGHT-library.html");
    match fs::read(&path) {
        Ok(page) => Ok(Some(page)),
        Err(e) => {
            println!(
                "cargo::warning=The licence notices of the Rust standard library are incomplete, \
                 could not read {}: {e}",
                path.display()
            );
            Ok(None)
        }
    }
}

fn std_library(has_page: bool, texts: &mut Texts) -> Result<Library> {
    let version = rustc(&["-vV"])?
        .lines()
        .find_map(|it| it.strip_prefix("release: "))
        .ok_or("rustc does not tell its release")?
        .to_owned();
    Ok(Library {
        name: "Rust standard library".to_owned(),
        version,
        license: Some("MIT OR Apache-2.0".to_owned()),
        url: "https://github.com/rust-lang/rust".to_owned(),
        texts: if has_page {
            vec![]
        } else {
            vec![apache_2_0(texts)]
        },
        texts_url: has_page.then_some(STD_LICENSES_URL),
    })
}

fn gzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

/// The third party packages `root` depends on, directly or not, sorted by name and version.
fn libraries(metadata: &Metadata, root: &str, texts: &mut Texts) -> Result<Vec<Library>> {
    let nodes: HashMap<&str, &Node> = metadata
        .resolve
        .nodes
        .iter()
        .map(|it| (it.id.as_str(), it))
        .collect();

    let mut used = HashSet::from([root]);
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        for dependency in nodes.get(id).iter().flat_map(|it| &it.deps) {
            let normal = dependency.dep_kinds.iter().any(|it| it.kind.is_none());
            if normal && used.insert(&dependency.pkg) {
                pending.push(&dependency.pkg);
            }
        }
    }

    let mut libraries: Vec<Library> = metadata
        .packages
        .iter()
        .filter(|it| it.source.is_some() && used.contains(it.id.as_str()))
        .map(|it| {
            Ok(Library {
                name: it.name.clone(),
                version: it.version.clone(),
                license: it.license.as_deref().map(normalize_license),
                url: it
                    .repository
                    .clone()
                    .filter(|it| it.starts_with("https://") || it.starts_with("http://"))
                    .unwrap_or_else(|| format!("https://crates.io/crates/{}", it.name)),
                texts: license_files(it, texts)?,
                texts_url: None,
            })
        })
        .collect::<Result<_>>()?;
    libraries.sort();
    Ok(libraries)
}

/// The licence files of a package, including those of third party code it contains.
fn license_files(package: &Package, texts: &mut Texts) -> Result<Vec<LicenseFile>> {
    let root = package
        .manifest_path
        .parent()
        .ok_or("a manifest is always in a directory")?;

    let mut paths = Vec::new();
    find_license_files(root, &mut paths)?;
    if let Some(path) = package.license_file.as_ref().map(|it| root.join(it))
        && path.is_file()
        && !paths.contains(&path)
    {
        paths.push(path);
    }
    paths.sort();

    // a licence in a subdirectory only covers that part of the crate
    let covered =
        package.license_file.is_some() || paths.iter().any(|it| it.parent() == Some(root));
    let fallback = if covered {
        None
    } else {
        fallback(package, texts)?
    };

    let files = paths
        .iter()
        .map(|path| {
            Ok(LicenseFile {
                file: path
                    .strip_prefix(root)
                    .unwrap_or(path)
                    .display()
                    .to_string(),
                text: texts.add(&String::from_utf8_lossy(&fs::read(path)?)),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    if !covered && fallback.is_none() {
        // reported as missing, even if there are licences of parts of the crate
        return Ok(vec![]);
    }
    Ok(fallback.into_iter().chain(files).collect())
}

/// The licence of a package that comes without its text.
fn fallback(package: &Package, texts: &mut Texts) -> Result<Option<LicenseFile>> {
    let path = Path::new(FALLBACKS_DIR).join(format!("{}.txt", package.name));
    if path.is_file() {
        return Ok(Some(LicenseFile {
            file: "LICENSE".to_owned(),
            text: texts.add(&fs::read_to_string(path)?),
        }));
    }
    let license = package.license.as_deref().map(normalize_license);
    // an expression with AND or parentheses does not split into single licences
    let apache = license.is_some_and(|it| it.split(" OR ").any(|it| it.trim() == "Apache-2.0"));
    Ok(apache.then(|| apache_2_0(texts)))
}

fn apache_2_0(texts: &mut Texts) -> LicenseFile {
    LicenseFile {
        file: "Apache-2.0 (standard text)".to_owned(),
        text: texts.add(APACHE_2_0),
    }
}

fn find_license_files(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if !SKIPPED_DIRS.contains(&name.as_str()) {
                find_license_files(&entry.path(), found)?;
            }
        } else if file_type.is_file() && is_license_file(&name) {
            found.push(entry.path());
        }
    }
    Ok(())
}

/// `name` in lower case. Source files about licences are none.
fn is_license_file(name: &str) -> bool {
    LICENSE_FILE_PREFIXES.iter().any(|it| name.starts_with(it)) && !name.ends_with(".rs")
}

/// Older crates separate alternative licences by a slash instead of the SPDX operator.
fn normalize_license(license: &str) -> String {
    license
        .split('/')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn package(name: &str, source: Option<&str>) -> serde_json::Value {
        json!({
            "id": name, "name": name, "version": "1.0.0", "license": "MIT/Apache-2.0",
            "repository": null, "source": source, "manifest_path": format!("/{name}/Cargo.toml"),
        })
    }

    #[test]
    fn lists_transitive_third_party_dependencies_with_their_licenses() {
        let dependency = |name: &str, kind: Option<&str>| json!({ "pkg": name, "dep_kinds": [{ "kind": kind }] });
        let dir = env::temp_dir().join(format!("aes67-rs-license-info-{}", std::process::id()));
        for (file, text) in [
            ("LICENSE-MIT", "Some\r\nlicence"),
            ("vendored/COPYING", "Some licence"),
            ("src/license.rs", "code"),
            ("tests/LICENSE", "test data"),
        ] {
            let path = dir.join("used").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut used = package("used", Some("registry"));
        used["manifest_path"] = json!(dir.join("used/Cargo.toml"));

        let metadata: Metadata = serde_json::from_value(json!({
            "workspace_root": "/",
            "packages": [
                package("app", None),
                package("internal", None),
                used,
                package("build-only", Some("registry")),
                package("dev-only", Some("registry")),
                package("unrelated", Some("registry")),
            ],
            "resolve": { "nodes": [
                { "id": "app", "deps": [
                    dependency("internal", None),
                    dependency("build-only", Some("build")),
                    dependency("dev-only", Some("dev")),
                ] },
                { "id": "internal", "deps": [dependency("used", None)] },
            ] },
        }))
        .unwrap();

        let mut texts = Texts::default();
        let libraries = libraries(&metadata, "app", &mut texts);
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(texts.texts, ["Some\nlicence"]);
        let file = |file: &str| LicenseFile {
            file: file.to_owned(),
            text: 0,
        };
        assert_eq!(
            libraries.unwrap(),
            [Library {
                name: "used".to_owned(),
                version: "1.0.0".to_owned(),
                license: Some("MIT OR Apache-2.0".to_owned()),
                url: "https://crates.io/crates/used".to_owned(),
                texts: vec![file("LICENSE-MIT"), file("vendored/COPYING")],
                texts_url: None,
            }]
        );
    }

    #[test]
    fn apache_2_0_is_the_fallback_only_where_it_can_be_chosen() {
        for (license, expected) in [
            ("MIT OR Apache-2.0", true),
            ("MIT/Apache-2.0", true),
            ("Apache-2.0", true),
            ("MIT", false),
            ("Apache-2.0 AND ISC", false),
            ("(MIT OR Apache-2.0) AND Unicode-3.0", false),
            ("Apache-2.0 WITH LLVM-exception", false),
        ] {
            let mut package = package("some-crate", Some("registry"));
            package["license"] = json!(license);
            let package = serde_json::from_value(package).unwrap();
            let fallback = fallback(&package, &mut Texts::default()).unwrap();
            assert_eq!(fallback.is_some(), expected, "{license}");
        }
    }

    #[test]
    fn normalizes_slashes() {
        assert_eq!(normalize_license("Apache-2.0 / MIT"), "Apache-2.0 OR MIT");
        assert_eq!(normalize_license(" EPL-2.0 OR MIT"), "EPL-2.0 OR MIT");
    }
}
