use std::path::PathBuf;

use repo_metadata::{RepositoryUpdate, TargetFile};

use super::*;

#[test]
fn should_refresh_metadata_ignores_ignored_file_updates() {
    let mut ignored_update = RepositoryUpdate::default();
    ignored_update
        .modified
        .insert(TargetFile::new(PathBuf::from("/repo/ignored.log"), true));
    assert!(!LocalGitRepoStatusModel::should_refresh_metadata(
        &ignored_update
    ));

    let mut tracked_update = RepositoryUpdate::default();
    tracked_update
        .modified
        .insert(TargetFile::new(PathBuf::from("/repo/src/main.rs"), false));
    assert!(LocalGitRepoStatusModel::should_refresh_metadata(
        &tracked_update
    ));

    let remote_ref_update = RepositoryUpdate {
        remote_ref_updated: true,
        ..Default::default()
    };
    assert!(LocalGitRepoStatusModel::should_refresh_metadata(
        &remote_ref_update
    ));
}

#[cfg(feature = "local_fs")]
#[test]
fn parse_branch_tracking_counts_accepts_git_rev_list_output() {
    assert_eq!(
        LocalGitRepoStatusModel::parse_branch_tracking_counts("2\t3\n"),
        Some((2, 3, 0))
    );
    assert_eq!(
        LocalGitRepoStatusModel::parse_branch_tracking_counts("10 0 4"),
        Some((10, 0, 4))
    );
    assert_eq!(
        LocalGitRepoStatusModel::parse_branch_tracking_counts("error"),
        None
    );
}

#[test]
fn main_branch_is_invalidated_by_head_and_ref_changes_only() {
    let mut file_edit = RepositoryUpdate::default();
    file_edit
        .modified
        .insert(TargetFile::new(PathBuf::from("/repo/src/main.rs"), false));
    assert!(!LocalGitRepoStatusModel::invalidates_main_branch(
        &file_edit
    ));

    for update in [
        RepositoryUpdate {
            commit_updated: true,
            ..Default::default()
        },
        RepositoryUpdate {
            remote_ref_updated: true,
            ..Default::default()
        },
    ] {
        assert!(LocalGitRepoStatusModel::invalidates_main_branch(&update));
    }
}

#[cfg(feature = "local_fs")]
mod model {
    use repo_metadata::DirectoryWatcher;
    use warp_util::standardized_path::StandardizedPath;
    use warpui::{App, ModelHandle};

    use super::*;
    use crate::code_review::diff_state::DiffStats;
    use crate::context_chips::display_chip::GitBranchTrackingStatus;

    fn metadata(main_branch: &str) -> GitStatusMetadata {
        GitStatusMetadata {
            current_branch_name: "feature".to_owned(),
            main_branch_name: main_branch.to_owned(),
            stats_against_head: DiffStats::default(),
            branch_tracking_status: GitBranchTrackingStatus::new("feature".to_owned(), None, 0, 0),
        }
    }

    fn repository(app: &mut App, temp_dir: &tempfile::TempDir) -> ModelHandle<Repository> {
        let watcher = app.add_singleton_model(DirectoryWatcher::new_for_testing);
        watcher.update(app, |watcher, ctx| {
            watcher
                .add_directory(
                    StandardizedPath::from_local_canonicalized(temp_dir.path()).unwrap(),
                    ctx,
                )
                .unwrap()
        })
    }

    fn test_model(
        app: &mut App,
        repository: &ModelHandle<Repository>,
        metadata: Option<GitStatusMetadata>,
    ) -> ModelHandle<LocalGitRepoStatusModel> {
        let repository = repository.clone();
        app.add_model(move |_| LocalGitRepoStatusModel::new_for_test(repository, metadata))
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = command::blocking::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn prompt_refresh_loads_only_without_watcher_or_data() {
        App::test((), |mut app| async move {
            let temp_dir = tempfile::TempDir::new().unwrap();
            let repository = repository(&mut app, &temp_dir);
            let cases = [
                (Some(1), Some(metadata("main")), false),
                (None, Some(metadata("main")), true),
                (Some(1), None, true),
            ];
            for (subscriber_id, data, expect_load) in cases {
                let model = test_model(&mut app, &repository, data);
                model.update(&mut app, |model, ctx| {
                    model.subscriber_id = subscriber_id;
                    model.refresh_metadata_for_prompt(ctx);
                    assert_eq!(
                        model.computing_metadata_abort_handle.is_some(),
                        expect_load,
                        "watched={:?}",
                        subscriber_id
                    );
                });
            }
        });
    }

    #[test]
    fn load_metadata_reuses_known_main_branch() {
        App::test((), |_app| async move {
            let temp_dir = tempfile::TempDir::new().unwrap();
            git(temp_dir.path(), &["init", "-q"]);
            git(
                temp_dir.path(),
                &["commit", "-q", "--allow-empty", "-m", "init"],
            );
            let path = temp_dir.path().to_path_buf();

            let known = LocalGitRepoStatusModel::load_metadata(
                path.clone(),
                Some("origin/trunk".to_owned()),
            )
            .await
            .unwrap();
            assert_eq!(known.main_branch_name, "origin/trunk");

            let detected = LocalGitRepoStatusModel::load_metadata(path, None)
                .await
                .unwrap();
            assert_eq!(detected.main_branch_name, "main");
        });
    }

    #[test]
    fn stale_load_does_not_cache_main_branch() {
        App::test((), |mut app| async move {
            let temp_dir = tempfile::TempDir::new().unwrap();
            let repository = repository(&mut app, &temp_dir);
            let model = test_model(&mut app, &repository, None);
            model.update(&mut app, |model, ctx| {
                model.main_branch_generation = 1;
                model.handle_metadata_result(Ok(metadata("stale")), 0, ctx);
                assert_eq!(model.main_branch_name, None);

                model.handle_metadata_result(Ok(metadata("main")), 1, ctx);
                assert_eq!(model.main_branch_name.as_deref(), Some("main"));
            });
        });
    }
}
