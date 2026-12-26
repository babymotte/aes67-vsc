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

use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The name of the file [`generate`] writes to the build script's `OUT_DIR`.
const FILE_NAME: &str = "libraries.json";

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Library {
    name: String,
    version: String,
    license: Option<String>,
    url: String,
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
/// `name`, `version`, `license` and `url`.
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
    let libraries = libraries(&metadata, &root.id);

    let out_file = Path::new(&env::var("OUT_DIR")?).join(FILE_NAME);
    fs::write(out_file, serde_json::to_string(&libraries)?)?;

    Ok(())
}

/// The third party packages `root` depends on, directly or not, sorted by name and version.
fn libraries(metadata: &Metadata, root: &str) -> Vec<Library> {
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
        .map(|it| Library {
            name: it.name.clone(),
            version: it.version.clone(),
            license: it.license.as_deref().map(normalize_license),
            url: it
                .repository
                .clone()
                .filter(|it| it.starts_with("https://") || it.starts_with("http://"))
                .unwrap_or_else(|| format!("https://crates.io/crates/{}", it.name)),
        })
        .collect();
    libraries.sort();
    libraries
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
    fn lists_transitive_third_party_dependencies_only() {
        let dependency = |name: &str, kind: Option<&str>| json!({ "pkg": name, "dep_kinds": [{ "kind": kind }] });
        let metadata: Metadata = serde_json::from_value(json!({
            "workspace_root": "/",
            "packages": [
                package("app", None),
                package("internal", None),
                package("used", Some("registry")),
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

        assert_eq!(
            libraries(&metadata, "app"),
            [Library {
                name: "used".to_owned(),
                version: "1.0.0".to_owned(),
                license: Some("MIT OR Apache-2.0".to_owned()),
                url: "https://crates.io/crates/used".to_owned(),
            }]
        );
    }

    #[test]
    fn normalizes_slashes() {
        assert_eq!(normalize_license("Apache-2.0 / MIT"), "Apache-2.0 OR MIT");
        assert_eq!(normalize_license(" EPL-2.0 OR MIT"), "EPL-2.0 OR MIT");
    }
}
