use repo_metadata::DirectoryWatcher;
use warp_util::standardized_path::StandardizedPath;
use warpui::{App, ModelHandle};

use super::*;
use crate::code_review::git_repo_model::GitRepoStatusModel;
use crate::test_util::settings::initialize_settings_for_tests;
use crate::util::git::{GhUnavailable, RepositoryInfo};

fn pr(number: u64) -> PrInfo {
    PrInfo {
        number,
        url: format!("https://github.com/warp/warp/pull/{number}"),
        state: "OPEN".to_string(),
        draft: false,
        base_branch: "main".to_string(),
    }
}

fn repository_info() -> RepositoryInfo {
    RepositoryInfo {
        name: "warp".to_string(),
        owner: Some("warpdotdev".to_string()),
        host: Some("github.com".to_string()),
    }
}

fn test_repository_handle(
    app: &mut App,
    temp_dir: &tempfile::TempDir,
) -> ModelHandle<repo_metadata::Repository> {
    let watcher_handle = app.add_singleton_model(DirectoryWatcher::new_for_testing);
    watcher_handle.update(app, |watcher, ctx| {
        watcher
            .add_directory(
                StandardizedPath::from_local_canonicalized(temp_dir.path()).unwrap(),
                ctx,
            )
            .unwrap()
    })
}

/// Builds an inert `GitHubRepoModel` over a throwaway sibling git-status
/// model. The model never subscribes or fetches; tests drive state directly.
fn new_github_repo_model_for_test(
    app: &mut App,
) -> (tempfile::TempDir, ModelHandle<LocalGitHubRepoModel>) {
    let temp_dir = tempfile::TempDir::new().unwrap();
    let repository = test_repository_handle(app, &temp_dir);
    let git_status =
        app.add_model(move |ctx| GitRepoStatusModel::new_local_for_test(repository, None, ctx));
    let model = app.add_model(move |_| LocalGitHubRepoModel::new_for_test(git_status));
    (temp_dir, model)
}

#[test]
fn pr_info_cleared_on_branch_change() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        // On feature-a with a cached PR.
        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-a".to_string());
            model.set_pr_info_for_test(Some(pr(123)), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.pr_info(), Some(&pr(123)));
        });

        // Switching branches clears the now-stale PR.
        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-b".to_string());
            if model.pr_info.take().is_some() {
                ctx.emit(GitHubRepoEvent::PrInfoChanged);
            }
        });
        model.read(&app, |model, _| {
            assert_eq!(model.pr_info(), None);
        });
    });
}

#[test]
fn repository_info_preserved_on_fetch_error() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.set_repository_info_for_test(Some(repository_info()), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });

        model.update(&mut app, |model, ctx| {
            model.handle_repository_info_result(Err(anyhow::anyhow!("gh failed")), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });
    });
}

#[test]
fn repository_info_cleared_on_authoritative_empty_result() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.set_repository_info_for_test(Some(repository_info()), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });

        model.update(&mut app, |model, ctx| {
            model.handle_repository_info_result(Ok(None), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), None);
        });
    });
}

#[test]
fn stopping_clears_repository_info_only_for_a_non_github_repo() {
    for (reason, kept) in [
        (GhUnavailable::NotLoggedIn, true),
        (GhUnavailable::NotGitHub, false),
    ] {
        App::test((), |mut app| async move {
            initialize_settings_for_tests(&mut app);
            let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
            model.update(&mut app, |model, ctx| {
                model.branch = Some("main".to_string());
                model.set_repository_info_for_test(Some(repository_info()), ctx);
                model.handle_fetch_result(Err(unavailable(reason)), "main".to_string(), ctx);
                assert_eq!(model.repository_info().is_some(), kept, "{reason}");
            });
        });
    }
}

#[test]
fn pr_info_cleared_when_branch_goes_away() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-a".to_string());
            model.set_pr_info_for_test(Some(pr(123)), ctx);
        });

        // Branch goes to `None` (e.g. metadata load failure / detached HEAD).
        model.update(&mut app, |model, ctx| {
            model.branch = None;
            if model.pr_info.take().is_some() {
                ctx.emit(GitHubRepoEvent::PrInfoChanged);
            }
        });
        model.read(&app, |model, _| {
            assert_eq!(model.pr_info(), None);
        });
    });
}

#[test]
fn repository_info_survives_branch_change() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);

        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature-a".to_string());
            model.set_repository_info_for_test(Some(repository_info()), ctx);
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });

        // Repository info is branch-independent — a branch change leaves it.
        model.update(&mut app, |model, _| {
            model.branch = Some("feature-b".to_string());
        });
        model.read(&app, |model, _| {
            assert_eq!(model.repository_info(), Some(&repository_info()));
        });
    });
}

fn unavailable(reason: GhUnavailable) -> anyhow::Error {
    anyhow::Error::new(reason)
}

fn take_launched(model: &mut LocalGitHubRepoModel) -> Vec<&'static str> {
    std::mem::take(model.launched.as_mut().unwrap())
}

#[test]
fn repo_gh_cannot_serve_runs_no_gh_until_config_changes() {
    for reason in [GhUnavailable::NotGitHub, GhUnavailable::NotLoggedIn] {
        App::test((), |mut app| async move {
            initialize_settings_for_tests(&mut app);
            let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
            model.update(&mut app, |model, ctx| {
                model.branch = Some("main".to_string());
                model.handle_repository_info_result(Err(unavailable(reason)), ctx);

                model.on_periodic_refresh(ctx);
                model.set_branch(Some("feature".to_string()), ctx);
                assert!(take_launched(model).is_empty());
                // Only the slow recheck stays scheduled.
                assert!(model.periodic_refresh_handle.is_some());
                assert_eq!(model.periodic_refresh_interval, STOPPED_RECHECK_INTERVAL);

                // A `.git/config` change checks once more.
                model.on_config_changed(ctx);
                assert_eq!(take_launched(model), ["repo", "pr"]);
                assert_eq!(
                    model.periodic_refresh_interval,
                    GITHUB_INFO_PERIODIC_REFRESH
                );
            });
        });
    }
}

#[test]
fn branch_pushing_off_github_skips_pr_view_until_branch_changes() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature".to_string());
            model.set_repository_info_for_test(Some(repository_info()), ctx);
            model.handle_fetch_result(
                Err(unavailable(GhUnavailable::BranchNotOnGitHub)),
                "feature".to_string(),
                ctx,
            );

            model.on_periodic_refresh(ctx);
            assert!(take_launched(model).is_empty());
            assert_eq!(model.periodic_refresh_interval, STOPPED_RECHECK_INTERVAL);

            model.set_branch(Some("other".to_string()), ctx);
            assert_eq!(take_launched(model), ["pr"]);
        });
    });
}

#[test]
fn periodic_refresh_polls_pr_but_not_known_repository_info() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        model.update(&mut app, |model, ctx| {
            model.branch = Some("main".to_string());
            model.on_periodic_refresh(ctx);
            assert_eq!(take_launched(model), ["pr", "repo"]);

            model.set_repository_info_for_test(Some(repository_info()), ctx);
            model.on_periodic_refresh(ctx);
            assert_eq!(take_launched(model), ["pr"]);
        });
    });
}

#[test]
fn manual_refresh_runs_gh_after_a_stop() {
    App::test((), |mut app| async move {
        initialize_settings_for_tests(&mut app);
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        model.update(&mut app, |model, ctx| {
            model.branch = Some("main".to_string());
            model.handle_repository_info_result(Err(unavailable(GhUnavailable::NotLoggedIn)), ctx);
            assert_eq!(
                *SessionSettings::as_ref(ctx).github_pr_chip_default_validation,
                GithubPrPromptChipDefaultValidation::Suppressed
            );

            // Code Review's refresh or a finished `gh` command, e.g. `gh auth login`.
            model.refresh_pr_info(ctx);
            assert_eq!(take_launched(model), ["repo", "pr"]);
        });
    });
}

#[test]
fn config_change_on_a_working_repo_refetches_only_repository_info_until_it_succeeds() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        model.update(&mut app, |model, ctx| {
            model.branch = Some("main".to_string());
            model.set_repository_info_for_test(Some(repository_info()), ctx);

            // E.g. git-town writing branch parents: one `gh repo view`, no `gh pr view`.
            model.on_config_changed(ctx);
            assert_eq!(take_launched(model), ["repo"]);

            // A transient failure keeps the old info marked stale, so the timer retries it.
            model.handle_repository_info_result(Err(anyhow::anyhow!("timed out")), ctx);
            model.on_periodic_refresh(ctx);
            assert_eq!(take_launched(model), ["pr", "repo"]);

            model.handle_repository_info_result(Ok(Some(repository_info())), ctx);
            model.on_periodic_refresh(ctx);
            assert_eq!(take_launched(model), ["pr"]);
        });
    });
}

#[test]
fn timer_keeps_a_branch_stop_while_repository_info_is_pending() {
    App::test((), |mut app| async move {
        let (_temp_dir, model) = new_github_repo_model_for_test(&mut app);
        model.update(&mut app, |model, ctx| {
            model.branch = Some("feature".to_string());
            model.handle_fetch_result(
                Err(unavailable(GhUnavailable::BranchNotOnGitHub)),
                "feature".to_string(),
                ctx,
            );
            // Repository info is still unknown (e.g. offline): the timer retries only that.
            model.on_timer(ctx);
            assert_eq!(take_launched(model), ["repo"]);

            model.handle_repository_info_result(Ok(Some(repository_info())), ctx);
            assert_eq!(model.periodic_refresh_interval, STOPPED_RECHECK_INTERVAL);
            model.on_timer(ctx);
            assert_eq!(take_launched(model), ["repo", "pr"]);
        });
    });
}
