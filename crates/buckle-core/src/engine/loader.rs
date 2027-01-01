//! Loads a revision from a directory tree: `buckle.yaml`, the units at
//! `DRIVER/ID/unit.yaml`, and the `vars` and `schedules` beside them.

use super::{LoadedModule, LoadedWorkload, Revision};
use crate::error::HumanizableResult;
use crate::model::{
    ClusterKind, Driver, FleetConfig, ModuleConfig, ScheduleDecl, StackConfig, UnitId,
    WorkloadConfig,
};
use crate::plan::RevisionId;
use crate::task::DirSource;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The file that pins a Terraform root module's providers.
pub const LOCK_FILE: &str = ".terraform.lock.hcl";

/// Whether a file or directory of this name travels in a revision's bundle:
/// hidden ones (`.git`, `.terraform`, editor swap files) do not, except the
/// lock file a stack's provider versions are pinned by. The server packs a
/// repository by this rule and the agent a local directory.
pub fn bundled(name: &str) -> bool {
    !name.starts_with('.') || name == LOCK_FILE
}

/// A path as operators see it in errors: relative to the revision root, with `/`
/// separators on every platform, so messages never carry the server's temp layout.
pub(super) fn shown(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The folders directly in `dir`, by name and in order; hidden ones and
/// what is not a folder are left out.
pub(super) fn folders(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect();
    out.sort();
    out
}

/// The file that makes a folder a unit.
const UNIT_FILE: &str = "unit.yaml";

/// The folder of a driver for what its units share (Terraform modules, say).
const SHARED: &str = "_shared";

/// The files beside a unit's `unit.yaml`, and the templates among them with
/// their text.
type UnitFiles = (Vec<PathBuf>, Vec<(PathBuf, String)>);

fn unit_files(dir: &Path) -> UnitFiles {
    let files: Vec<PathBuf> = walk(dir)
        .iter()
        .filter_map(|p| Some(p.strip_prefix(dir).ok()?.to_path_buf()))
        .filter(|p| p.as_os_str() != UNIT_FILE)
        .collect();
    let templates = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "j2"))
        .filter_map(|p| Some((p.clone(), std::fs::read_to_string(dir.join(p)).ok()?)))
        .collect();
    (files, templates)
}

/// Why `id` cannot name a unit, if it cannot: paths, selectors, keys and
/// addresses hold it.
fn id_problem(id: &str) -> Option<String> {
    let valid = id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    (!valid).then(|| {
        format!("'{id}' cannot name a unit; use letters, digits, '-', '_' and '.', starting with a letter or digit")
    })
}

/// What starts each entry of an error that lists several problems.
const PROBLEM: &str = "\n  - ";

/// Each problem that made [`load_dir`] refuse a configuration.
pub fn problems(error: &crate::Error) -> Vec<String> {
    let text = crate::error::one_line(error);
    if super::is_old_layout(error) {
        return vec![text];
    }
    match text.split_once(&format!(" units cannot be read:{PROBLEM}")) {
        Some((_, list)) => list.split(PROBLEM).map(str::to_owned).collect(),
        None => vec![text],
    }
}

/// Reads `buckle.yaml`, every `DRIVER/ID/unit.yaml`, `schedules/*.yaml` and
/// the `vars` files. What is wrong with any unit is reported together.
pub fn load_dir(root: &Path, id: RevisionId) -> crate::Result<Revision> {
    let fleet_path = root.join("buckle.yaml");
    let fleet_yaml = std::fs::read_to_string(&fleet_path).map_err(|e| {
        crate::error::wrap_user(
            e,
            format!(
                "Could not read {} in {}.",
                shown(root, &fleet_path),
                root.display()
            ),
            &["Point Buckle at a configuration directory containing buckle.yaml."],
        )
    })?;
    if let Some(old) = super::legacy::refusal(root, &fleet_yaml) {
        return Err(old);
    }
    let fleet = FleetConfig::parse(&fleet_yaml)?;

    let mut modules = Vec::new();
    let mut workloads = Vec::new();
    let mut stacks = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    // Those of other programs are the ones that a target names.
    let outside = fleet.fleet.clusters.values().filter_map(|c| match c.kind {
        ClusterKind::Outside(_) => Some(Driver::from(c.kind)),
        ClusterKind::Nomad | ClusterKind::Kubernetes => None,
    });
    let drivers: BTreeSet<Driver> = Driver::ALL.into_iter().chain(outside).collect();
    for &driver in &drivers {
        let parent = root.join(driver.as_str());
        for file in std::fs::read_dir(&parent).into_iter().flatten().flatten() {
            let path = file.path();
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            if path.is_file()
                && path.extension().is_some_and(|e| e == "yaml" || e == "yml")
                && !stem.starts_with('.')
            {
                problems.push(format!(
                    "{} is not in a unit's folder; a unit is {driver}/{stem}/{UNIT_FILE}",
                    shown(root, &path)
                ));
            }
        }
        for name in folders(&parent) {
            if name == SHARED {
                continue;
            }
            let dir = parent.join(&name);
            let path = UnitId::new(driver, &name);
            if !dir.join(UNIT_FILE).is_file() {
                let misnamed = ["unit.yml", "module.yaml", "workload.yaml", "stack.yaml"]
                    .into_iter()
                    .find(|f| dir.join(f).is_file());
                problems.push(match misnamed {
                    Some(file) => format!("{path}/{file} has to be called {UNIT_FILE}"),
                    None if driver == Driver::Terraform => format!("{path}/ has no {UNIT_FILE}; modules that several units use go in {driver}/{SHARED}/"),
                    None => format!("{path}/ has no {UNIT_FILE}"),
                });
                continue;
            }
            if let Some(problem) = id_problem(&name) {
                problems.push(format!("{path}/: {problem}"));
                continue;
            }
            let yaml = std::fs::read_to_string(dir.join(UNIT_FILE)).to_human_error()?;
            let loaded = match driver {
                Driver::Host => ModuleConfig::parse(&name, &yaml).map(|config| {
                    modules.push(LoadedModule {
                        config,
                        templates: unit_files(&dir).1,
                        digest: digest(&dir, [""]).0,
                        source: Arc::new(DirSource::new(dir)),
                    });
                }),
                Driver::Nomad | Driver::Kubernetes | Driver::Outside(_) => driver
                    .cluster()
                    .map_or(Ok(None), |kind| {
                        WorkloadConfig::parse(kind, &name, &yaml).map(Some)
                    })
                    .map(|config| workloads.extend(config.map(|c| load_workload(dir, c)))),
                Driver::Terraform => StackConfig::parse(&name, &yaml)
                    .map(|config| stacks.push(super::stacks::load(root, config))),
            };
            if let Err(e) = loaded {
                problems.push(crate::error::one_line(&e));
            }
        }
    }
    for folder in folders(root) {
        if drivers.iter().any(|d| d.as_str() == folder) {
            continue;
        }
        let stray = folders(&root.join(&folder))
            .into_iter()
            .find(|id| root.join(&folder).join(id).join(UNIT_FILE).is_file());
        if let Some(id) = stray {
            problems.push(format!(
                "{folder}/{id}/{UNIT_FILE} is not in a driver's folder ({}), and no target in buckle.yaml has `driver: {folder}`",
                Driver::names()
            ));
        }
    }
    if !problems.is_empty() {
        return Err(crate::error::user(
            match &problems[..] {
                [one] => one.clone(),
                _ => format!(
                    "{} units cannot be read:{PROBLEM}{}",
                    problems.len(),
                    problems.join(PROBLEM)
                ),
            },
            &["Fix what is listed and run `buckle validate` again."],
        ));
    }

    let mut schedules = indexmap::IndexMap::new();
    let schedules_dir = root.join("schedules");
    if schedules_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&schedules_dir)
            .to_human_error()?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|e| e == "yaml" || e == "yml")
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        entries.sort();
        for path in entries {
            let name = path
                .file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let yaml = std::fs::read_to_string(&path).to_human_error()?;
            let schedule = ScheduleDecl::parse(&yaml).map_err(|e| {
                crate::error::wrap_user(
                    e,
                    format!("The schedule at {} is invalid.", shown(root, &path)),
                    &["Fix the schedule and run `buckle validate` again."],
                )
            })?;
            if schedules.insert(name.clone(), schedule).is_some() {
                return Err(crate::error::user(
                    format!("Two files under schedules/ declare the schedule '{name}'."),
                    &["Keep one of schedules/<name>.yaml and schedules/<name>.yml."],
                ));
            }
        }
    }

    let mut var_files = indexmap::IndexMap::new();
    for (index, overlay) in fleet.vars.iter().enumerate() {
        if let Some(file) = &overlay.file {
            let escapes = file.is_absolute()
                || file.has_root()
                || file.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::Prefix(_)
                    )
                });
            if escapes {
                return Err(crate::error::user(
                    format!(
                        "The vars overlay {} in buckle.yaml names the file '{}', which is outside the configuration.",
                        index + 1,
                        file.display()
                    ),
                    &[
                        "Give overlay files as paths relative to the directory of buckle.yaml, without '..'.",
                    ],
                ));
            }
            let path = root.join(file);
            let yaml = std::fs::read_to_string(&path).map_err(|e| {
                crate::error::wrap_user(
                    e,
                    format!("The vars file {} could not be read.", shown(root, &path)),
                    &["Check the `vars` list in buckle.yaml."],
                )
            })?;
            let value: serde_yaml::Value = serde_yaml::from_str(&yaml).to_human_error()?;
            var_files.insert(file.clone(), value);
        }
    }

    let mut revision = Revision {
        id,
        fleet,
        modules,
        workloads,
        var_files,
        stacks,
        schedules,
        index: Default::default(),
    };
    super::stacks::place(&mut revision);
    Ok(revision)
}

fn load_workload(dir: PathBuf, config: WorkloadConfig) -> LoadedWorkload {
    let (files, templates) = unit_files(&dir);
    let found = config
        .jobs()
        .filter_map(|j| j.file.as_deref())
        .filter(|f| files.iter().any(|known| known.as_path() == Path::new(f)))
        .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
        .flat_map(|text| super::task_actions::discover(&text))
        .collect();
    LoadedWorkload {
        task_actions: super::task_actions::name(&config, found),
        digest: digest(&dir, [""]).0,
        config,
        source: Arc::new(DirSource::new(dir)),
        files,
        templates,
    }
}

/// The digest of the files that a bundle carries under each of `bases`,
/// directories of `root`, and their paths relative to it.
pub(super) fn digest<P: AsRef<Path>>(
    root: &Path,
    bases: impl IntoIterator<Item = P>,
) -> (crate::Digest, Vec<PathBuf>) {
    let mut hasher = Sha256::new();
    let mut tree = Vec::new();
    for base in bases {
        for file in super::stacks::files_in(&root.join(&base)) {
            let path = base.as_ref().join(&file);
            let shown = path.to_string_lossy().replace('\\', "/");
            let content = std::fs::read(root.join(&path)).unwrap_or_default();
            for part in [shown.as_bytes(), &content] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part);
            }
            tree.push(path);
        }
    }
    (
        crate::Digest::from_hex(hex::encode(hasher.finalize())),
        tree,
    )
}

/// Every file under `root`, in order.
pub(super) fn walk(root: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_the_minimal_fixture() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/config/minimal");
        let rev = load_dir(&root, RevisionId::new("test")).expect("fixture loads");
        assert_eq!(rev.fleet.version, 3);
        let names: Vec<&str> = rev.modules.iter().map(|m| m.config.name.as_str()).collect();
        assert_eq!(names, vec!["motd", "sysctl"]);
        assert!(
            rev.modules[0]
                .templates
                .iter()
                .any(|(p, _)| p.ends_with("motd.j2"))
        );
        assert_eq!(rev.var_files.len(), 1);
    }

    fn repository(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    fn load(files: &[(&str, &str)]) -> crate::Result<Revision> {
        load_dir(repository(files).path(), RevisionId::new("t"))
    }

    #[test]
    fn units_load_with_the_files_beside_them() {
        let rev = load(&[
            ("buckle.yaml", "version: 3\n"),
            (
                "nomad/paste/unit.yaml",
                "spec:\n  resources: [paste.volume.hcl, paste.nomad.hcl]\n",
            ),
            ("nomad/paste/paste.nomad.hcl", "job \"paste\" {}"),
            ("nomad/paste/paste.volume.hcl", "name = \"paste\""),
            (
                "kubernetes/grafana/unit.yaml",
                "spec:\n  resources: [manifests/grafana.yaml.j2]\n",
            ),
            (
                "kubernetes/grafana/manifests/grafana.yaml.j2",
                "image: grafana:{{ vars.v }}",
            ),
            ("host/empty/unit.yaml", ""),
            ("host/_shared/notes.md", "read by other tools"),
            ("host/README.md", "notes"),
            ("host/.cache/x", ""),
            ("docs/a/notes.md", ""),
        ])
        .unwrap();
        let paths: Vec<String> = rev
            .workloads
            .iter()
            .map(|w| w.config.path().to_string())
            .collect();
        assert_eq!(paths, ["nomad/paste", "kubernetes/grafana"]);
        assert_eq!(rev.modules.len(), 1);
        let paste = rev.workload("paste").unwrap();
        assert_eq!(paste.files.len(), 2);
        assert!(paste.templates.is_empty());
        let (path, _) = &rev.workload("grafana").unwrap().templates[0];
        assert_eq!(path, Path::new("manifests/grafana.yaml.j2"));
    }

    #[rstest::rstest]
    #[case::no_unit_file(&[("host/half/notes.md", "")], &["host/half/ has no unit.yaml"])]
    #[case::a_module_beside_the_units(&[("terraform/half/main.tf", "")], &["terraform/half/ has no unit.yaml", "terraform/_shared/"])]
    #[case::another_name(&[("host/half/unit.yml", "")], &["host/half/unit.yml has to be called unit.yaml"])]
    #[case::no_folder(&[("host/half.yaml", "")], &["host/half/unit.yaml"])]
    #[case::a_key_written_twice(&[("host/a/unit.yaml", "vars:\n  x: 1\n  x: 2\n")], &["host/a/unit.yaml", "twice", "\"x\""])]
    #[case::old_removal(&[("host/a/unit.yaml", "removal: { policy: leave }\n")], &["`removal: keep`"])]
    #[case::tasks_as_spec(&[("host/a/unit.yaml", "spec: []\n")], &["spec: { tasks: […] }"])]
    #[case::not_a_driver(&[("docker/web/unit.yaml", "")], &["docker/web/unit.yaml", "driver's folder"])]
    #[case::a_name_no_path_can_hold(&[("host/a@b/unit.yaml", "")], &["'a@b' cannot name a unit"])]
    #[case::every_problem_at_once(
        &[("host/a/unit.yaml", "tasks: []\n"), ("nomad/b/unit.yaml", "bogus: 1\n")],
        &["2 units", "host/a/unit.yaml", "goes under `spec`", "nomad/b/unit.yaml", "bogus"]
    )]
    fn a_folder_that_is_not_a_unit_is_an_error(
        #[case] files: &[(&str, &str)],
        #[case] says: &[&str],
    ) {
        let files: Vec<_> = [("buckle.yaml", "version: 3\n")]
            .iter()
            .chain(files)
            .copied()
            .collect();
        let message = load(&files).unwrap_err().message();
        for part in says {
            assert!(message.contains(part), "{part}: {message}");
        }
    }

    /// A terraform unit runs on the one target its `when` selects.
    #[rstest::rstest]
    #[case::the_only_one("    home: { driver: terraform }\n", "", "home")]
    #[case::by_label(
        "    home: { driver: terraform }\n    cloud: { driver: terraform, labels: { zone: cloud } }\n",
        "when: 'target.labels.zone == \"cloud\"'\n",
        "cloud"
    )]
    #[case::two(
        "    home: { driver: terraform }\n    cloud: { driver: terraform }\n",
        "",
        ""
    )]
    #[case::none("    nomad: { driver: nomad }\n", "", "")]
    fn a_terraform_unit_finds_its_target(
        #[case] targets: &str,
        #[case] unit: &str,
        #[case] runs_on: &str,
    ) {
        let fleet = format!("version: 3\nfleet:\n  targets:\n{targets}");
        let rev = load(&[
            ("buckle.yaml", &fleet),
            ("terraform/dns/unit.yaml", unit),
            ("terraform/_shared/record/main.tf", ""),
        ])
        .unwrap();
        assert_eq!(rev.stack("dns").unwrap().config.runner, runs_on);
    }

    #[test]
    fn schedules_load_by_file_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("buckle.yaml"), "version: 3\n").unwrap();
        std::fs::create_dir_all(dir.path().join("schedules")).unwrap();
        for (file, yaml) in [
            (
                "weekly.yaml",
                "cron: '0 4 * * SUN'\nunit: host/packages\naction: upgrade\n",
            ),
            (
                "nightly.yml",
                "cron: '@daily'\nunit: nomad/grafana\naction: restart\n",
            ),
            ("README.md", "not a schedule"),
        ] {
            std::fs::write(dir.path().join("schedules").join(file), yaml).unwrap();
        }
        let rev = load_dir(dir.path(), RevisionId::new("t")).unwrap();
        let names: Vec<&str> = rev.schedules.keys().map(String::as_str).collect();
        assert_eq!(names, vec!["nightly", "weekly"]);
        assert_eq!(rev.schedules["weekly"].unit.to_string(), "host/packages");

        std::fs::write(
            dir.path().join("schedules/weekly.yml"),
            "cron: '@daily'\nunit: host/m\naction: a\n",
        )
        .unwrap();
        assert!(load_dir(dir.path(), RevisionId::new("t")).is_err());
    }

    #[rstest::rstest]
    #[case("/etc/passwd")]
    #[case("../outside.yaml")]
    #[case("vars/../../outside.yaml")]
    fn vars_overlay_files_must_stay_inside_the_revision(#[case] file: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("buckle.yaml"),
            format!("version: 3\nvars:\n  - file: '{file}'\n"),
        )
        .unwrap();
        let err = load_dir(dir.path(), RevisionId::new("t")).unwrap_err();
        assert!(
            err.description().contains("outside the configuration"),
            "{}",
            err.description()
        );
    }
}
