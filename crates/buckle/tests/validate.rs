//! What `validate` says about the specs of the built-in task and health
//! check kinds, before any host sees them.

use buckle_core::engine::loader::load_dir;
use buckle_core::engine::validate::validate;
use buckle_core::plan::RevisionId;
use buckle_std as _;
use rstest::rstest;

fn errors(unit: &str) -> Vec<String> {
    let repo = tempfile::tempdir().expect("tempdir");
    let write = |path: &str, text: &str| {
        let path = repo.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    };
    write("buckle.yaml", "version: 3\n");
    write("host/web/unit.yaml", unit);
    write("host/web/web.conf", "");
    write("host/web/files/old.conf", "");
    let revision = load_dir(repo.path(), RevisionId::new("r")).expect("the repository loads");
    validate(&revision)
        .expect("validates")
        .errors
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[rstest]
#[case::fine(
    "spec: { tasks: [file.copy: { src: web.conf, dest: /etc/web.conf, mode: '0644' }] }",
    None
)]
#[case::a_field_it_does_not_take(
    "spec: { tasks: [file.copy: { src: web.conf, dst: /etc/web.conf, dest: /x }] }",
    Some("does not take `dst`")
)]
#[case::a_field_it_needs(
    "spec: { tasks: [file.copy: { src: web.conf }] }",
    Some("needs `dest`")
)]
#[case::a_file_that_is_not_there(
    "spec: { tasks: [file.copy: { src: gone.conf, dest: /x }] }",
    Some("'gone.conf', which is not in host/web/")
)]
#[case::a_file_left_behind_in_the_move(
    "spec: { tasks: [file.copy: { src: old.conf, dest: /x }] }",
    Some("`files/old.conf` is, so move it")
)]
#[case::a_check_over_an_old_name(
    "health: [filter: { expr: 'host.facts.os.family == \"debian\"' }]",
    Some("`target.facts.os.family`")
)]
#[case::a_check_with_a_wrong_field(
    "health: [http: { uri: 'http://a' }]",
    Some("does not take `uri`")
)]
fn specs_are_checked_without_a_host(#[case] unit: &str, #[case] says: Option<&str>) {
    let found = errors(unit);
    match says {
        None => assert_eq!(found, Vec::<String>::new()),
        Some(text) => assert!(found.iter().any(|e| e.contains(text)), "{found:#?}"),
    }
}
