use super::*;
fn put(p: impl AsRef<Path>, b: impl AsRef<[u8]>) {
    fs::create_dir_all(p.as_ref().parent().unwrap()).unwrap();
    fs::write(p, b).unwrap();
}
fn options(op: &str, kind: Kind, name: &str, source: Option<PathBuf>) -> Options {
    Options {
        op: op.into(),
        kind: Some(kind),
        name: Some(name.into()),
        scope: Some(Scope::Project),
        source,
        ..Default::default()
    }
}
pub(super) fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let d = crate::config::test_support::tempdir();
    let root = d.path().join("native");
    let source = d.path().join("source");
    put(
        source.join("SKILL.md"),
        "---\nname: demo\ndescription: fixture\n---\nbody",
    );
    fs::create_dir(&root).unwrap();
    (d, root, source)
}

#[test]
fn inspect_spends_inventory_budget_only_on_matching_resources() {
    let (_dir, root, source) = fixture();
    mutate(
        &root,
        &options("install", Kind::Skill, "demo", Some(source)),
        None,
    )
    .unwrap();
    put(root.join("packages/legacy/SKILL.md"), b"legacy package");
    for index in 0..=MAX_FILES {
        put(root.join(format!("skills/unrelated-{index}")), b"unrelated");
    }

    let skill = catalog(&root, &options("inspect", Kind::Skill, "demo", None)).unwrap();
    assert_eq!(skill["resources"].as_array().unwrap().len(), 1);
    assert!(skill["resources"][0]["observed"].is_object());
    assert_eq!(skill["resources"][0]["ownership"], "resource");
    let package = catalog(&root, &options("inspect", Kind::Package, "legacy", None)).unwrap();
    assert_eq!(package["resources"].as_array().unwrap().len(), 1);
    assert!(package["resources"][0]["observed"].is_object());

    let list = Options {
        op: "list".into(),
        scope: Some(Scope::Project),
        ..Default::default()
    };
    assert_eq!(
        catalog(&root, &list).unwrap_err(),
        "catalog exceeds entry limit"
    );
    put(root.join("native-packages.json"), b"{invalid json");
    assert!(catalog(&root, &options("inspect", Kind::Skill, "demo", None)).is_ok());
    assert!(catalog(&root, &options("inspect", Kind::Package, "legacy", None)).is_ok());
    let scoped_list = Options {
        kind: Some(Kind::Package),
        ..list
    };
    let scoped = catalog(&root, &scoped_list).unwrap();
    assert_eq!(scoped["resources"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["resources"][0]["name"], "legacy");
}

#[test]
fn published_package_update_requires_an_owned_release_and_a_newer_version() {
    let (_dir, root, source) = fixture();
    let mut install = options("install", Kind::Package, "demo", Some(source.clone()));
    install.version = Some("1.0.0".into());
    let mut update = options("update", Kind::Package, "demo", Some(source.clone()));
    update.version = Some("1.1.0".into());
    let old_release = "https://example.com/demo/1.0.0/release.json";
    let new_release = "https://example.com/demo/1.1.0/release.json";
    assert!(mutate(&root, &update, Some(new_release)).is_err());

    mutate(&root, &install, None).unwrap();
    assert!(mutate(&root, &update, Some(new_release))
        .unwrap_err()
        .contains("local path"));
    mutate(&root, &options("remove", Kind::Package, "demo", None), None).unwrap();
    mutate(&root, &install, Some(old_release)).unwrap();
    put(source.join("SKILL.md"), "updated bundle");
    assert_eq!(
        mutate(&root, &update, Some(new_release)).unwrap()["outcome"],
        "replaced"
    );
    let record = &packages(&root).unwrap().packages[0];
    assert_eq!(record.version, "1.1.0");
    assert_eq!(record.source, new_release);
    assert_eq!(
        mutate(&root, &update, Some(new_release)).unwrap()["outcome"],
        "unchanged"
    );

    update.version = Some("1.0.0".into());
    assert!(mutate(&root, &update, Some(old_release))
        .unwrap_err()
        .contains("cannot downgrade"));
    update.version = Some("1.1.0".into());
    put(source.join("SKILL.md"), "changed bytes at the same version");
    assert!(mutate(&root, &update, Some(new_release))
        .unwrap_err()
        .contains("different release provenance or content"));
    assert_eq!(
        fs::read(root.join("packages/demo/SKILL.md")).unwrap(),
        b"updated bundle"
    );
}

#[test]
fn install_distinguishes_active_publication_from_an_abandoned_journal() {
    let (_dir, root, source) = fixture();
    let install = options("install", Kind::Skill, "demo", Some(source));
    let publisher = publication_lease(&root, true, true).unwrap().unwrap();
    put(root.join(JOURNAL), b"{}");
    let busy = mutate(&root, &install, None).unwrap_err();
    assert!(busy.contains("in use"), "{busy}");
    drop(publisher);
    let abandoned = mutate(&root, &install, None).unwrap_err();
    assert!(
        abandoned.contains("incomplete resource transaction"),
        "{abandoned}"
    );
    assert_eq!(fs::read(root.join(JOURNAL)).unwrap(), b"{}");
    assert!(!root.join("skills/demo").exists());
}

#[test]
fn first_install_publishes_alongside_live_hosts_but_replacement_waits() {
    let (_dir, root, source) = fixture();
    let host = shared_lease(&root).unwrap();
    for kind in [Kind::Package, Kind::Skill] {
        let install = options("install", kind, "demo", Some(source.clone()));
        assert_eq!(
            mutate(&root, &install, None).unwrap()["outcome"],
            "installed"
        );
        assert_eq!(
            mutate(&root, &install, None).unwrap()["outcome"],
            "unchanged"
        );
        let remove = options("remove", kind, "demo", None);
        assert!(mutate(&root, &remove, None).unwrap_err().contains("in use"));
    }
    let reader = publication_read_lease(&root).unwrap();
    let install = options("install", Kind::Skill, "another", Some(source));
    assert!(mutate(&root, &install, None)
        .unwrap_err()
        .contains("in use"));
    drop(reader);
    let writer = publication_lease(&root, true, true).unwrap();
    let inspect = options("inspect", Kind::Skill, "demo", None);
    assert!(catalog(&root, &inspect).unwrap_err().contains("in use"));
    assert!(publication_read_lease(&root)
        .err()
        .unwrap()
        .contains("in use"));
    assert!(mutate(&root, &install, None)
        .unwrap_err()
        .contains("in use"));
    drop(writer);
    drop(host);
    let remove = options("remove", Kind::Skill, "demo", None);
    assert_eq!(mutate(&root, &remove, None).unwrap()["outcome"], "removed");
}

#[cfg(target_os = "macos")]
#[test]
fn first_extension_install_with_a_live_host_is_visible_to_the_catalog() {
    let (dir, root, _) = fixture();
    let source = dir.path().join("fixture.dylib");
    fs::copy("/bin/echo", &source).unwrap();
    let _host = shared_lease(&root).unwrap();
    let install = options("install", Kind::Extension, "fresh", Some(source.clone()));
    assert_eq!(
        mutate(&root, &install, None).unwrap()["outcome"],
        "installed"
    );
    let inspect = options("inspect", Kind::Extension, "fresh", None);
    assert_eq!(
        catalog(&root, &inspect).unwrap()["resources"][0]["installed"],
        true
    );
    let update = options("update", Kind::Extension, "fresh", Some(source));
    assert!(mutate(&root, &update, None).unwrap_err().contains("in use"));
}

#[test]
fn leases_distinguish_contention_from_errors_and_keep_observation_guard() {
    let (_dir, root, _) = fixture();
    let (guard, busy) = observation_lease(&root).unwrap();
    assert!(guard.is_none() && !busy);
    assert!(!root.join(LEASE).exists());
    let a = Lease::acquire(&root, false, true).unwrap().unwrap();
    let b = Lease::acquire(&root, false, true).unwrap().unwrap();
    assert!(matches!(
        Lease::acquire(&root, true, false),
        Err(LeaseError::Contended)
    ));
    let (catalog_guard, busy) = observation_lease(&root).unwrap();
    assert!(busy);
    drop(a);
    drop(b);
    assert!(matches!(
        Lease::acquire(&root, true, false),
        Err(LeaseError::Contended)
    ));
    drop(catalog_guard);
    let (idle, busy) = observation_lease(&root).unwrap();
    assert!(!busy);
    assert!(matches!(
        Lease::acquire(&root, false, false),
        Err(LeaseError::Contended)
    ));
    drop(idle);
    assert!(matches!(
        lock_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        LeaseError::Other(_)
    ));
    fs::remove_file(root.join(LEASE)).unwrap();
    fs::create_dir(root.join(LEASE)).unwrap();
    assert!(matches!(
        Lease::acquire(&root, true, false),
        Err(LeaseError::Other(_))
    ));
}

#[test]
fn copy_is_bounded_and_failure_preserves_old_install() {
    let (_dir, root, source) = fixture();
    mutate(
        &root,
        &options("install", Kind::Skill, "demo", Some(source.clone())),
        None,
    )
    .unwrap();
    let old = inventory(&root.join("skills/demo")).unwrap();
    let receipt = fs::read(root.join(RECEIPTS)).unwrap();
    let expected = inventory(&source).unwrap();
    put(
        source.join("SKILL.md"),
        "changed and larger than the previously inventoried input",
    );
    let temp = tempfile::tempdir_in(&root).unwrap();
    assert!(copy_snapshot(Kind::Skill, &source, &temp.path().join("copy"), &expected).is_err());
    assert_eq!(old, inventory(&root.join("skills/demo")).unwrap());
    assert_eq!(receipt, fs::read(root.join(RECEIPTS)).unwrap());
    fs::remove_file(source.join("SKILL.md")).unwrap();
    assert!(mutate(
        &root,
        &options("update", Kind::Skill, "demo", Some(source)),
        None
    )
    .is_err());
    assert_eq!(receipt, fs::read(root.join(RECEIPTS)).unwrap());
}

fn transaction(root: &Path) -> (tempfile::TempDir, Vec<(PathBuf, Option<PathBuf>)>) {
    put(root.join("skills/demo/SKILL.md"), "old resource");
    put(root.join(RECEIPTS), "old receipts");
    put(root.join("packages.json"), "old registry");
    let s = stage_dir(root).unwrap();
    put(s.path().join("snapshot/SKILL.md"), "new resource");
    put(s.path().join("receipts"), "new receipts");
    put(s.path().join("registry"), "new registry");
    let c = vec![
        (
            PathBuf::from("skills/demo"),
            Some(s.path().join("snapshot")),
        ),
        (PathBuf::from(RECEIPTS), Some(s.path().join("receipts"))),
        (
            PathBuf::from("packages.json"),
            Some(s.path().join("registry")),
        ),
    ];
    (s, c)
}
fn assert_old(root: &Path) {
    assert_eq!(
        fs::read(root.join("skills/demo/SKILL.md")).unwrap(),
        b"old resource"
    );
    assert_eq!(fs::read(root.join(RECEIPTS)).unwrap(), b"old receipts");
    assert_eq!(
        fs::read(root.join("packages.json")).unwrap(),
        b"old registry"
    );
    assert!(!root.join(JOURNAL).exists());
}
#[test]
fn publication_failures_and_crashes_restore_every_target_boundary() {
    for checkpoint in 0..=6 {
        let (_dir, root, _) = fixture();
        let _lease = mutation_lease(&root).unwrap();
        let (stage, changes) = transaction(&root);
        let error = publish(&root, changes, stage, |step| {
            if step == checkpoint {
                Err("injected filesystem publication failure".into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(error.contains("injected"));
        assert_old(&root);
        let (stage, changes) = transaction(&root);
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            publish(&root, changes, stage, |step| {
                assert_ne!(step, checkpoint, "simulated process interruption");
                Ok(())
            })
        }));
        assert!(crash.is_err());
        assert!(root.join(JOURNAL).is_file());
        assert!(ensure_complete(&root).is_err());
        assert!(recover(&root).unwrap());
        assert!(!recover(&root).unwrap());
        assert_old(&root);
    }
}
#[test]
fn actual_rename_registry_write_and_remove_failures_preserve_old_bytes() {
    for target in 0..3 {
        let (_dir, root, _) = fixture();
        let _lease = mutation_lease(&root).unwrap();
        let (stage, changes) = transaction(&root);
        let doomed = changes[target].1.clone().unwrap();
        let error = publish(&root, changes, stage, |step| {
            if step == target * 2 + 1 {
                remove_path(&doomed)?;
            }
            Ok(())
        })
        .unwrap_err();
        assert!(!error.is_empty());
        assert_old(&root);
    }
    let (_dir, root, source) = fixture();
    mutate(
        &root,
        &options("install", Kind::Skill, "demo", Some(source)),
        None,
    )
    .unwrap();
    let receipt = fs::read(root.join(RECEIPTS)).unwrap();
    let content = fs::read(root.join("skills/demo/SKILL.md")).unwrap();
    let stage = stage_dir(&root).unwrap();
    // A real create_new failure while staging registry bytes, before any activation.
    fs::create_dir(stage.path().join("receipts")).unwrap();
    assert!(write_new(&stage.path().join("receipts"), b"x").is_err());
    assert_eq!(fs::read(root.join(RECEIPTS)).unwrap(), receipt);
    assert_eq!(
        fs::read(root.join("skills/demo/SKILL.md")).unwrap(),
        content
    );
    let changes = vec![
        (PathBuf::from("skills/demo"), None),
        (PathBuf::from(RECEIPTS), None),
    ];
    assert!(publish(&root, changes, stage, |step| if step == 3 {
        Err("remove publication failed".into())
    } else {
        Ok(())
    })
    .is_err());
    assert_eq!(fs::read(root.join(RECEIPTS)).unwrap(), receipt);
    assert_eq!(
        fs::read(root.join("skills/demo/SKILL.md")).unwrap(),
        content
    );
}
#[test]
fn recovery_refuses_changed_targets_and_unsafe_journal_paths() {
    let (_dir, root, _) = fixture();
    let (stage, changes) = transaction(&root);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        publish(&root, changes, stage, |step| {
            assert_ne!(step, 2);
            Ok(())
        })
    }));
    put(root.join("skills/demo/user-file"), "do not delete");
    assert!(recover(&root).unwrap_err().contains("changed"));
    assert_eq!(
        fs::read(root.join("skills/demo/user-file")).unwrap(),
        b"do not delete"
    );
    let mut j: Journal = serde_json::from_slice(&fs::read(root.join(JOURNAL)).unwrap()).unwrap();
    j.changes[0].target = "../outside".into();
    fs::write(root.join(JOURNAL), json_bytes(&j).unwrap()).unwrap();
    assert!(recover(&root).is_err());
}
#[test]
fn catalog_cannot_observe_a_paused_half_publication_and_never_creates_locks() {
    let (_dir, root, source) = fixture();
    let o = Options {
        op: "list".into(),
        scope: Some(Scope::Project),
        ..Default::default()
    };
    assert_eq!(catalog(&root, &o).unwrap()["resources"], json!([]));
    assert!(!root.join(LEASE).exists());
    mutate(
        &root,
        &options("install", Kind::Skill, "demo", Some(source)),
        None,
    )
    .unwrap();
    let (entered, wait) = std::sync::mpsc::channel();
    let (resume, go) = std::sync::mpsc::channel();
    let thread_root = root.clone();
    let thread = std::thread::spawn(move || {
        let _lease = mutation_lease(&thread_root).unwrap();
        let stage = stage_dir(&thread_root).unwrap();
        put(stage.path().join("snapshot/SKILL.md"), "new snapshot");
        let changes = vec![(
            PathBuf::from("skills/demo"),
            Some(stage.path().join("snapshot")),
        )];
        publish(&thread_root, changes, stage, |step| {
            if step == 1 {
                entered.send(()).unwrap();
                go.recv().unwrap();
            }
            Ok(())
        })
        .unwrap();
    });
    wait.recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(catalog(&root, &o).unwrap_err().contains("in use"));
    resume.send(()).unwrap();
    thread.join().unwrap();
    assert!(catalog(&root, &o).unwrap()["resources"][0]["diagnostics"]
        .to_string()
        .contains("differs"));
}
#[test]
fn bounded_input_depth_width_receipts_and_next_state_do_not_publish_invalid_installs() {
    let (_dir, root, source) = fixture();
    let inv = inventory(&source).unwrap();
    let mut r = Receipts::default();
    for n in 0..128 {
        let name = format!("skill-{n}");
        r.resources.push(Receipt {
            kind: Kind::Skill,
            target: Kind::Skill.target(&name),
            name,
            source: source.clone(),
            release: None,
            version: None,
            inventory: inv.clone(),
        });
    }
    fs::write(root.join(RECEIPTS), json_bytes(&r).unwrap()).unwrap();
    let before = fs::read(root.join(RECEIPTS)).unwrap();
    let e = mutate(
        &root,
        &options("install", Kind::Skill, "overflow", Some(source.clone())),
        None,
    )
    .unwrap_err();
    assert!(e.contains("128"), "{e}");
    assert_eq!(before, fs::read(root.join(RECEIPTS)).unwrap());
    assert!(!root.join("skills/overflow").exists());
    let args = [
        "install",
        "v",
        "--scope",
        "project",
        "--path",
        "source",
        "--version",
        "",
    ];
    assert!(parse(Some(Kind::Skill), &args.map(str::to_owned)).is_err());
    let mut deep = source.clone();
    for _ in 0..34 {
        deep.push("d");
        fs::create_dir(&deep).unwrap();
    }
    assert!(inventory(&source).unwrap_err().contains("depth"));
    fs::remove_dir_all(source.join("d")).unwrap();
    for n in 0..MAX_FILES {
        put(source.join(format!("file-{n}")), "x");
    }
    assert!(inventory(&source).unwrap_err().contains("budget"));
}
#[test]
fn corrupt_metadata_missing_legacy_owners_mismatch_and_modified_installs_fail_closed() {
    let (_dir, root, source) = fixture();
    let o = options("install", Kind::Skill, "demo", Some(source.clone()));
    fs::write(root.join(RECEIPTS), "broken").unwrap();
    assert!(mutate(&root, &o, None).is_err());
    assert_eq!(fs::read(root.join(RECEIPTS)).unwrap(), b"broken");
    fs::remove_file(root.join(RECEIPTS)).unwrap();
    let lib = source.with_extension(std::env::consts::DLL_EXTENSION);
    put(&lib, "opaque native candidate");
    fs::write(root.join("native-packages.json"),json!([{"name":"native-owner","version":"1","artifacts":[format!("native.{}",std::env::consts::DLL_EXTENSION)]}]).to_string()).unwrap();
    assert!(mutate(
        &root,
        &options("install", Kind::Extension, "native", Some(lib)),
        None,
    )
    .unwrap_err()
    .contains("legacy"));
    mutate(
        &root,
        &options("install", Kind::Package, "bundle", Some(source.clone())),
        None,
    )
    .unwrap();
    let before = fs::read(root.join(RECEIPTS)).unwrap();
    let mut p = packages(&root).unwrap();
    p.packages[0].source = "another-provider".into();
    fs::write(root.join("packages.json"), json_bytes(&p).unwrap()).unwrap();
    assert!(mutate(
        &root,
        &options("remove", Kind::Package, "bundle", None),
        None
    )
    .unwrap_err()
    .contains("disagrees"));
    assert_eq!(fs::read(root.join(RECEIPTS)).unwrap(), before);
    fs::write(
        root.join("packages.json"),
        json_bytes(&Packages::default()).unwrap(),
    )
    .unwrap();
    fs::write(
        root.join(RECEIPTS),
        json_bytes(&Receipts::default()).unwrap(),
    )
    .unwrap();
    mutate(&root, &o, None).unwrap();
    put(root.join("skills/demo/unowned"), "keep");
    assert!(
        mutate(&root, &options("remove", Kind::Skill, "demo", None), None)
            .unwrap_err()
            .contains("changed")
    );
    assert_eq!(fs::read(root.join("skills/demo/unowned")).unwrap(), b"keep");
}
#[cfg(windows)]
#[test]
fn legacy_target_aliases_cannot_bypass_owned_windows_paths() {
    let (_dir, root, source) = fixture();
    let library = source.with_extension("dll");
    put(&library, "native");
    mutate(
        &root,
        &options("install", Kind::Extension, "Foo", Some(library)),
        None,
    )
    .unwrap();
    assert!(legacy_unowned_targets(&root, &[root.join("extensions/foo.dll")]).is_err());
    let outside = root.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    let link = root.join("alias");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&outside)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(legacy_unowned_targets(&root, &[link.join("anything.dll")]).is_err());
    fs::remove_dir(link).unwrap();
}

/// A snapshot copy of a native artifact must be loadable, and the recorded
/// inventory must describe the copy rather than the source.
///
/// On macOS an unre-signed copy is refused by the kernel at first code-page
/// fault and the whole host is killed (no stderr, exit 137), so signing has to
/// happen while staging, before publication. Re-signing rewrites bytes, so the
/// receipt has to be built from the post-signing inventory — otherwise every
/// later ownership check reports "content changed" against a good install.
#[cfg(target_os = "macos")]
#[test]
fn staged_native_snapshot_is_signed_and_inventory_describes_the_copy() {
    let (_dir, root, _) = fixture();
    // `tempfile` lands under /var on macOS, which is a symlink to /private/var;
    // resource paths reject links, so address the real tree.
    let base = fs::canonicalize(_dir.path()).unwrap();
    // Any signed Mach-O works: only the signature/bytes relationship matters.
    let source = base.join("source/extensions/plugin.dylib");
    put(&source, fs::read("/bin/echo").unwrap());
    let observed = inventory(&source).unwrap();
    let staged = base.join("staged");
    let copied = copy_snapshot(Kind::Extension, &source, &staged, &observed).unwrap();
    assert_ne!(
        copied.files[0].sha256, observed.files[0].sha256,
        "the staged artifact was not re-signed"
    );
    assert_eq!(
        copied,
        inventory(&staged).unwrap(),
        "the returned inventory must describe the staged bytes"
    );
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-d", "--verbose=4"])
        .arg(&staged)
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("linker-signed"),
        "the staged artifact kept its build-time signature"
    );
    let _ = root;
}

/// Only `extensions/` artifacts are native; a same-suffix data file elsewhere in
/// a Package is not.
///
/// The kernel only ever maps the direct children of `extensions/` (that is what
/// `validate_source` accepts), so `skills/x/assets/data.dylib` is ordinary data.
/// Re-signing it would rewrite a file the host treats as content.
#[cfg(target_os = "macos")]
#[test]
fn package_resigns_only_direct_extension_artifacts() {
    assert!(is_package_artifact(Path::new("extensions/plugin.dylib")));
    assert!(is_package_artifact(Path::new("extensions/nested.dylib")));
    assert!(!is_package_artifact(Path::new(
        "skills/demo/assets/data.dylib"
    )));
    assert!(!is_package_artifact(Path::new("prompts/foo.dylib")));
    assert!(!is_package_artifact(Path::new("themes/bar.dylib")));
    assert!(!is_package_artifact(Path::new("extensions/plugin.txt")));
    assert!(!is_package_artifact(Path::new("extensions/a/b.dylib")));
}

/// Re-signing must be stable: two installs of the same source have to leave the
/// same bytes behind, so the second one reports `unchanged` instead of
/// "already installed".
///
/// `codesign --sign -` would otherwise derive the ad-hoc identifier from the file
/// NAME, so the same bytes staged under two different names sign to different
/// bytes — an unchanged install would then look changed. The identifier is pinned
/// for exactly that reason; this stages under two different names to prove it.
#[cfg(target_os = "macos")]
#[test]
fn repeated_native_install_is_idempotent() {
    let (_dir, _root, _) = fixture();
    let base = fs::canonicalize(_dir.path()).unwrap();
    let source = base.join("source/extensions/plugin.dylib");
    put(&source, fs::read("/bin/echo").unwrap());
    let observed = inventory(&source).unwrap();
    fs::create_dir_all(base.join("txn-a")).unwrap();
    fs::create_dir_all(base.join("txn-b")).unwrap();
    let first =
        copy_snapshot(Kind::Extension, &source, &base.join("txn-a/one"), &observed).unwrap();
    let second =
        copy_snapshot(Kind::Extension, &source, &base.join("txn-b/two"), &observed).unwrap();
    assert_eq!(
        first.files[0].sha256, second.files[0].sha256,
        "signing the same source twice produced different bytes"
    );
    assert_eq!(first, second);
}

/// A Skill directory never has native artifacts signed.
///
/// `validate_source` for `Kind::Skill` only requires `SKILL.md`; it does not
/// reserve an `extensions/` subtree. A skill may therefore legitimately carry an
/// ordinary asset such as `extensions/example.dylib`, and that file is content.
/// Signing it would rewrite a file the host never loads as a library.
#[cfg(target_os = "macos")]
#[test]
fn skill_directory_never_resigns_same_suffix_assets() {
    let (_dir, _root, _) = fixture();
    let base = fs::canonicalize(_dir.path()).unwrap();
    let source = base.join("skill");
    put(source.join("SKILL.md"), "---\nname: demo\n---\nbody");
    // Non-Mach-O data that happens to use the library suffix, in a path that a
    // Package would have treated as an artifact.
    put(source.join("extensions/example.dylib"), b"plain data\n");
    let observed = inventory(&source).unwrap();
    let copied = copy_snapshot(Kind::Skill, &source, &base.join("skill-copy"), &observed).unwrap();
    assert_eq!(
        copied, observed,
        "a Skill snapshot must be byte-identical to its source"
    );
    assert_eq!(
        fs::read(base.join("skill-copy/extensions/example.dylib")).unwrap(),
        b"plain data\n"
    );
}

/// The same path *is* an artifact when the source is a Package.
#[cfg(target_os = "macos")]
#[test]
fn package_artifact_selection_differs_from_skill() {
    assert!(is_package_artifact(Path::new("extensions/example.dylib")));
    // Skill selection is empty regardless of path, which the kind match encodes;
    // this guards the helper boundary the reviewer called out.
    assert!(!is_package_artifact(Path::new("assets/example.dylib")));
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_retains_publication_guard_until_resource_discovery_finishes() {
    let (dir, _, source) = fixture();
    let cwd = dir.path().canonicalize().unwrap();
    let root = cwd.join(".rpi");
    let home = crate::config::AgentHome::from_option(Some(cwd.join("agent"))).unwrap();
    let args = crate::args::Args {
        no_session: true,
        no_extensions: true,
        project_only: true,
        ..Default::default()
    };
    let resolved = crate::provider::resolve(
        &home,
        Some("anthropic"),
        Some(crate::provider::DEFAULT_MODEL_ID),
        None,
        Some("fixture"),
        None,
    )
    .unwrap();
    let prepared = crate::session::prepare_extensions(&home, &args, &cwd, true).unwrap();
    let install = options("install", Kind::Skill, "demo", Some(source));
    assert!(mutate(&root, &install, None)
        .unwrap_err()
        .contains("in use"));

    let (running, _, _reload) =
        crate::session::build_prepared(&home, &resolved, &args, &cwd, true, prepared)
            .await
            .unwrap();
    assert!(running.get_resources().await.unwrap().skills.is_none());
    assert_eq!(
        mutate(&root, &install, None).unwrap()["outcome"],
        "installed"
    );
    assert!(running.get_resources().await.unwrap().skills.is_none());
    let (next, _, _reload) = crate::session::build(&home, &resolved, &args, &cwd, true)
        .await
        .unwrap();
    let skills = next.get_resources().await.unwrap().skills.unwrap();
    assert_eq!(
        skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
        ["demo"]
    );
}

#[test]
fn extension_installers_reject_mixed_ownership_and_allow_removing_old_snapshots() {
    let (_dir, root, _) = fixture();
    let root = root.canonicalize().unwrap();
    let library = root.parent().unwrap().join(format!(
        "{}demo_extension{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let bytes = if cfg!(target_os = "macos") {
        fs::read("/bin/echo").unwrap()
    } else {
        b"native test artifact".to_vec()
    };
    put(&library, &bytes);
    let registry = root.join("native-packages.json");
    let package = crate::install::InstalledNativePackage {
        name: "demo_extension".into(),
        version: "1.2.3".into(),
        source: None,
        prebuilt: None,
        artifacts: Vec::new(),
        retired_stable_artifacts: None,
    };
    let install_native = || {
        crate::install::install_native_package_with_assets_at(
            &root.join("extensions"),
            &registry,
            package.clone(),
            std::slice::from_ref(&library),
            &[],
            true,
        )
    };
    let snapshot_name = "demo-extension";
    let install = options(
        "install",
        Kind::Extension,
        snapshot_name,
        Some(library.clone()),
    );
    let remove = options("remove", Kind::Extension, snapshot_name, None);
    let inspect = options("inspect", Kind::Extension, &package.name, None);
    let snapshot = root.join(Kind::Extension.target(snapshot_name));
    mutate(&root, &install, None).unwrap();
    let snapshot_bytes = fs::read(&snapshot).unwrap();
    let snapshot_receipts = fs::read(root.join(RECEIPTS)).unwrap();
    assert!(install_native().unwrap_err().contains("managed snapshot"));
    assert!(!registry.exists());

    fs::remove_file(&snapshot).unwrap();
    let missing = catalog(&root, &inspect).unwrap();
    let item = &missing["resources"][0];
    assert!(item["observed"].is_null());
    assert_eq!(item["installed"], true);
    assert_eq!(item["selectable"]["extensions"], json!([]));
    put(&snapshot, &snapshot_bytes);
    mutate(&root, &remove, None).unwrap();

    let native_paths = install_native().unwrap();
    let native = catalog(&root, &inspect).unwrap();
    assert_eq!(native["resources"][0]["path"], json!(&native_paths[0]));
    assert!(mutate(&root, &install, None)
        .unwrap_err()
        .contains("rpi uninstall demo_extension"));
    assert!(!snapshot.exists());

    // Recreate a mixed install written by older rpi versions.
    put(&snapshot, &snapshot_bytes);
    put(root.join(RECEIPTS), &snapshot_receipts);
    let mixed = catalog(&root, &inspect).unwrap();
    assert_eq!(mixed["resources"].as_array().unwrap().len(), 2);
    assert!(mixed["diagnostics"][0].as_str().unwrap().contains("both"));
    mutate(&root, &remove, None).unwrap();
    assert!(!snapshot.exists());
    assert!(native_paths[0].is_file());
    assert!(registry.is_file());

    // A pre-ledger record can load the snapshot itself via crate-name fallback.
    fs::remove_file(&native_paths[0]).unwrap();
    let legacy_registry = json_bytes(&[package]).unwrap();
    put(&registry, &legacy_registry);
    put(&snapshot, &snapshot_bytes);
    put(root.join(RECEIPTS), &snapshot_receipts);
    assert_eq!(
        crate::install::active_global_native_package_artifacts_at(&root).unwrap(),
        vec![snapshot.clone()]
    );
    let shared = catalog(&root, &inspect).unwrap();
    let resources = shared["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    assert!(resources
        .iter()
        .all(|item| item["path"] == json!(&snapshot)));
    assert!(mutate(&root, &remove, None)
        .unwrap_err()
        .contains("shared with native installation"));
    assert_eq!(fs::read(&snapshot).unwrap(), snapshot_bytes);
    assert_eq!(fs::read(root.join(RECEIPTS)).unwrap(), snapshot_receipts);
    assert_eq!(fs::read(&registry).unwrap(), legacy_registry);
}

#[test]
fn extension_inspect_resolves_registered_names_and_reports_missing_artifacts() {
    let (_dir, root, _) = fixture();
    let root = root.canonicalize().unwrap();
    let active = format!(
        "demo_extension-v1.2.3-{}{}",
        "a".repeat(32),
        std::env::consts::DLL_SUFFIX
    );
    let legacy = format!(
        "{}old_extension{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let registry = root.join("native-packages.json");
    put(
        &registry,
        json_bytes(&json!([
            {"name": "demo-extension", "version": "1.2.3", "artifacts": [&active]},
            {"name": "old-extension", "version": "0.1.0"}
        ]))
        .unwrap(),
    );
    let path = root.join("extensions").join(&active);
    put(&path, b"active");
    put(root.join("extensions").join(&legacy), b"legacy");
    let inspect =
        |name: &str| catalog(&root, &options("inspect", Kind::Extension, name, None)).unwrap();
    let current = inspect("demo-extension");
    let item = &current["resources"][0];
    assert_eq!(current["resources"].as_array().unwrap().len(), 1);
    assert_eq!(item["name"], "demo-extension");
    assert_eq!(item["ownership"], "legacy-native");
    assert_eq!(item["selectable"]["extensions"], json!([&path]));
    assert_eq!(
        inspect(path.file_stem().unwrap().to_str().unwrap()),
        current
    );
    assert_eq!(
        inspect("old-extension")["resources"][0]["ownership"],
        "legacy-native"
    );

    fs::remove_file(root.join("extensions").join(&legacy)).unwrap();
    let missing_legacy = inspect("old-extension");
    let item = &missing_legacy["resources"][0];
    assert!(item["path"].is_null());
    assert_eq!(item["installed"], true);
    assert_eq!(item["selectable"]["extensions"], json!([]));

    fs::remove_file(&path).unwrap();
    let missing = inspect("demo-extension");
    let item = &missing["resources"][0];
    assert_eq!(item["path"], json!(&path));
    assert_eq!(item["installed"], true);
    assert!(item["observed"].is_null());
    assert_eq!(item["selectable"]["extensions"], json!([]));
    assert!(item["diagnostics"][0]
        .as_str()
        .unwrap()
        .contains("could not be observed"));
}
