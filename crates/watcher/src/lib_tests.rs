use super::*;

/// APP-5243 / WARP-CLIENT-DEV-XT3: an empty path must never reach the platform watcher, because
/// macOS turns it into a null-`CFError` release that traps and kills the process.
#[test]
fn empty_paths_never_reach_the_platform_watcher() {
    assert!(ensure_watchable_path(Path::new("")).is_err());

    let directory = std::env::temp_dir();
    assert_eq!(ensure_watchable_path(&directory).ok(), Some(directory));
}

// notify's `DebouncedEvent` carries std's `Instant`.
#[allow(clippy::disallowed_types)]
fn rename_event(mode: RenameMode, paths: &[&str]) -> DebouncedEvent {
    let mut event =
        notify_debouncer_full::notify::Event::new(EventKind::Modify(ModifyKind::Name(mode)));
    for path in paths {
        event = event.add_path(PathBuf::from(path));
    }
    DebouncedEvent::new(event, std::time::Instant::now())
}

#[test]
fn rename_without_a_reported_source_is_an_added_file() {
    // Linux reports git's `config.lock` -> `config` as a lone "renamed to" once the lock file
    // is filtered out.
    let update = deduplicate_and_merge_raw_notifier_events(&[rename_event(
        RenameMode::To,
        &["/r/.git/config"],
    )])
    .unwrap();
    assert!(update.added.contains(Path::new("/r/.git/config")));
}

#[test]
fn rename_without_a_reported_target_is_a_deleted_file() {
    let update = deduplicate_and_merge_raw_notifier_events(&[
        rename_event(RenameMode::From, &["/home/u/.kube"]),
        rename_event(RenameMode::From, &["/home/u/other"]),
    ])
    .unwrap();
    assert!(update.deleted.contains(Path::new("/home/u/.kube")));
    assert!(update.deleted.contains(Path::new("/home/u/other")));
}

#[test]
fn paired_rename_is_still_a_move() {
    let update = deduplicate_and_merge_raw_notifier_events(&[
        rename_event(RenameMode::From, &["/r/a"]),
        rename_event(RenameMode::To, &["/r/b"]),
    ])
    .unwrap();
    assert_eq!(
        update.moved.get(Path::new("/r/b")).map(PathBuf::as_path),
        Some(Path::new("/r/a"))
    );
    assert!(update.added.is_empty() && update.deleted.is_empty());
}

#[test]
fn file_created_and_renamed_out_of_view_stays_added() {
    // `git add` on Linux: `index.lock` is created, then renamed over the filtered `index`.
    let create = DebouncedEvent::new(
        notify_debouncer_full::notify::Event::new(EventKind::Create(
            notify_debouncer_full::notify::event::CreateKind::File,
        ))
        .add_path(PathBuf::from("/r/.git/index.lock")),
        rename_event(RenameMode::From, &[]).time,
    );
    let update = deduplicate_and_merge_raw_notifier_events(&[
        create,
        rename_event(RenameMode::From, &["/r/.git/index.lock"]),
    ])
    .unwrap();
    assert!(update.added.contains(Path::new("/r/.git/index.lock")));
    assert!(update.deleted.is_empty());
}
