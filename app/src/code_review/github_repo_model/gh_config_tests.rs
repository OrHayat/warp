use warpui::App;
use watcher::BulkFilesystemWatcherEvent;

use super::GhConfigWatcher;

#[test]
fn test_missing_config_dir_reports_change_only_once_it_appears() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("gh");
    App::test((), |mut app| async move {
        let model = app.add_model(|ctx| GhConfigWatcher::new_for_test(dir.clone(), ctx));
        let event = BulkFilesystemWatcherEvent::default();

        // An unrelated change in the watched ancestor while the directory is missing.
        let changed = model.update(&mut app, |me, ctx| me.handle_fs_event(&event, ctx));
        assert!(!changed);
        model.read(&app, |me, _| assert!(!me.is_watching_dir()));

        std::fs::create_dir(&dir).unwrap();
        let changed = model.update(&mut app, |me, ctx| me.handle_fs_event(&event, ctx));
        assert!(changed);
        model.read(&app, |me, _| assert!(me.is_watching_dir()));

        // Any later change inside the directory counts.
        let changed = model.update(&mut app, |me, ctx| me.handle_fs_event(&event, ctx));
        assert!(changed);
    });
}
