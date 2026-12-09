use std::path::PathBuf;
use std::time::Duration;

use settings::Setting as _;
use warp_errors::report_if_error;
use warpui::r#async::SpawnedFutureHandle;
use warpui::{Entity, ModelContext, ModelHandle, SingletonEntity as _};

use super::GitHubRepoEvent;
use super::gh_config::GhConfigWatcher;
use crate::code_review::git_repo_model::{GitRepoStatusEvent, GitRepoStatusModel};
#[cfg(feature = "local_tty")]
use crate::terminal::local_shell::LocalShellState;
use crate::terminal::session_settings::{GithubPrPromptChipDefaultValidation, SessionSettings};
use crate::util::git::{
    GhUnavailable, PrInfo, RepositoryInfo, get_pr_for_branch, get_repository_info,
    is_gh_missing_error,
};

const PR_INFO_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const GITHUB_INFO_PERIODIC_REFRESH: Duration = Duration::from_secs(60);
/// How often a stopped model asks `gh` again anyway, for changes its watchers can't see
/// (e.g. a submodule's config, a credential refreshed outside `gh`'s config directory).
const STOPPED_RECHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
const REPOSITORY_INFO_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-repository model that owns the GitHub-sourced metadata lifecycle for a
/// single repo — the values fetched through the (relatively expensive) `gh`
/// CLI rather than local `git`:
///   - `pr_info` for the current branch (`gh pr view`), and
///   - `repository_info` (name/owner) for the repo (`gh repo view`).
///
/// `GitHubRepoModel` is created lazily when a consumer asks for it via
/// [`crate::code_review::git_repo_model::GitRepoModels::subscribe_github_repo`].
/// While at least one strong `ModelHandle<GitHubRepoModel>` is alive, the model:
///   - tracks the current branch by subscribing to its sibling
///     [`GitRepoStatusModel`] for `MetadataChanged` events,
///   - fetches `gh pr view` for the current branch on creation, on branch
///     change, and on a periodic timer,
///   - fetches `gh repo view` on creation, retrying on the timer until it
///     succeeds (independent of the branch),
///   - stops polling when `gh` reports a [`GhUnavailable`] failure, and asks again when
///     `.git/config` or `gh`'s config changes, on a manual refresh, every 15 minutes, and,
///     for a branch that pushes off GitHub, when the branch changes, and
///   - emits [`GitHubRepoEvent`] when the cached PR or repository info moves.
///
/// `repository_info` is intentionally NOT refreshed on branch change: the
/// repo's name/owner does not depend on the checked-out branch, so a branch
/// flip must not trigger a fresh `gh repo view`.
///
/// When the last strong handle is dropped, the model is torn down and any
/// in-flight `gh` fetch is aborted. The sibling [`GitRepoStatusModel`] is
/// retained via a strong handle, so creating a `LocalGitHubRepoModel` keeps git
/// status alive for as long as GitHub info is needed.
pub struct LocalGitHubRepoModel {
    repo_path: PathBuf,
    /// Strong handle to the sibling git-status model. Keeps it alive so we
    /// always have a branch source.
    git_status: ModelHandle<GitRepoStatusModel>,
    /// Current branch name, mirrored from `git_status`. `None` until the
    /// sibling's metadata is available.
    branch: Option<String>,
    /// PR info for `branch`. `None` means no fetch has succeeded yet, the
    /// branch has no PR, or fetching is suppressed (gh missing/auth error).
    pr_info: Option<PrInfo>,
    /// Repository info (name/owner) returned by `gh repo view`. Branch-
    /// independent; fetched on creation and re-checked on the periodic tick.
    repository_info: Option<RepositoryInfo>,
    /// Handle for the in-flight `gh pr view` fetch, if any. Aborted in `Drop`.
    /// Used to avoid overlapping PR-info fetches; branch changes abort the
    /// current handle before starting a new branch's fetch.
    refreshing_pr_info_abort_handle: Option<SpawnedFutureHandle>,
    /// Handle for the in-flight `gh repo view` fetch, if any. Aborted in
    /// `Drop`. Used to avoid overlapping repository-info fetches.
    repository_info_abort_handle: Option<SpawnedFutureHandle>,
    /// Handle for the pending periodic-refresh tick. Aborted in `Drop` so
    /// the timer doesn't outlive the model. `None` while there is nothing to poll.
    periodic_refresh_handle: Option<SpawnedFutureHandle>,
    /// The delay `periodic_refresh_handle` was started with.
    periodic_refresh_interval: Duration,
    /// Repository info was fetched before a config change and is re-fetched until a fetch
    /// after it succeeds.
    repository_info_stale: bool,
    /// Set when `gh` cannot serve this repo; no `gh` runs until a config change.
    unavailable: Option<GhUnavailable>,
    /// A branch whose push target `gh` cannot map to GitHub; no `gh pr view` for it.
    pr_unavailable_branch: Option<String>,
    /// Test-only: when set, fetches are recorded here instead of spawned.
    #[cfg(test)]
    launched: Option<Vec<&'static str>>,
}

impl Entity for LocalGitHubRepoModel {
    type Event = GitHubRepoEvent;
}

impl LocalGitHubRepoModel {
    /// Create a new per-repo GitHub-info model.
    ///
    /// Subscribes to `git_status` for `MetadataChanged` events to track the
    /// current branch, and to `.git/config` and `gh` config changes to re-check
    /// after a stop. Seeds `branch` from the sibling's current metadata (if any),
    /// kicks off the initial `gh repo view` and PR fetches, and schedules the
    /// periodic refresh.
    pub(crate) fn new(
        repo_path: PathBuf,
        git_status: ModelHandle<GitRepoStatusModel>,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        let branch = git_status
            .as_ref(ctx)
            .metadata(ctx)
            .map(|m| m.current_branch_name.clone());

        // Track branch changes from the sibling. Only PR info depends on the
        // branch — repository info is deliberately left untouched here.
        ctx.subscribe_to_model(&git_status, |me, _, event, ctx| match event {
            GitRepoStatusEvent::MetadataChanged => {
                let new_branch = me
                    .git_status
                    .as_ref(ctx)
                    .metadata(ctx)
                    .map(|m| m.current_branch_name.clone());
                me.set_branch(new_branch, ctx);
            }
            GitRepoStatusEvent::ConfigChanged => me.on_config_changed(ctx),
        });
        // `gh auth login`/`logout` rewrite `gh`'s config.
        if ctx.has_singleton_model::<GhConfigWatcher>() {
            let gh_config = GhConfigWatcher::handle(ctx);
            ctx.subscribe_to_model(&gh_config, |me, _, _, ctx| me.recheck(ctx));
        }

        let mut model = Self {
            repo_path,
            git_status,
            branch,
            pr_info: None,
            repository_info: None,
            refreshing_pr_info_abort_handle: None,
            repository_info_abort_handle: None,
            periodic_refresh_handle: None,
            periodic_refresh_interval: GITHUB_INFO_PERIODIC_REFRESH,
            repository_info_stale: false,
            unavailable: None,
            pr_unavailable_branch: None,
            #[cfg(test)]
            launched: None,
        };

        // Fetch repository info which is branch-independent.
        model.fetch_repository_info(ctx);

        // Fetch PR info if the branch is known.
        model.fetch_pr_info(ctx);

        // Poll to pick up PR changes and recover from transient `gh` failures.
        model.sync_periodic_refresh(ctx);
        model
    }

    fn set_branch(&mut self, new_branch: Option<String>, ctx: &mut ModelContext<Self>) {
        if new_branch == self.branch {
            return;
        }
        self.branch = new_branch;
        self.pr_unavailable_branch = None;
        if self.pr_info.take().is_some() {
            ctx.emit(GitHubRepoEvent::PrInfoChanged);
        }
        if let Some(handle) = self.refreshing_pr_info_abort_handle.take() {
            handle.abort();
        }
        self.fetch_pr_info(ctx);
        self.sync_periodic_refresh(ctx);
    }

    /// `.git/config` holds the remotes and branch push targets: a stopped model checks
    /// everything again, a working one only re-fetches the repository's GitHub identity.
    fn on_config_changed(&mut self, ctx: &mut ModelContext<Self>) {
        if self.is_stopped() {
            self.recheck(ctx);
            return;
        }
        self.repository_info_stale = true;
        if let Some(handle) = self.repository_info_abort_handle.take() {
            handle.abort();
        }
        self.fetch_repository_info(ctx);
        self.sync_periodic_refresh(ctx);
    }

    /// Re-checks everything once after `gh`'s config changed, on a manual refresh after a stop,
    /// and periodically while stopped: remotes, branch push targets and `gh`'s known hosts.
    fn recheck(&mut self, ctx: &mut ModelContext<Self>) {
        self.unavailable = None;
        self.pr_unavailable_branch = None;
        self.repository_info_stale = true;
        for handle in [
            self.repository_info_abort_handle.take(),
            self.refreshing_pr_info_abort_handle.take(),
        ]
        .into_iter()
        .flatten()
        {
            handle.abort();
        }
        self.fetch_repository_info(ctx);
        self.fetch_pr_info(ctx);
        self.sync_periodic_refresh(ctx);
    }

    /// Whether a [`GhUnavailable`] answer stopped `gh` for the repo or the current branch.
    fn is_stopped(&self) -> bool {
        self.unavailable.is_some()
            || (self.branch.is_some() && self.pr_unavailable_branch == self.branch)
    }

    fn can_fetch_pr(&self) -> bool {
        self.unavailable.is_none()
            && self.branch.is_some()
            && self.pr_unavailable_branch != self.branch
    }

    /// PR state changes on GitHub without any local signal, so it is polled while it
    /// can be fetched; repository info is retried only until it is known and current.
    fn has_polling_work(&self) -> bool {
        self.can_fetch_pr()
            || (self.unavailable.is_none()
                && (self.repository_info.is_none() || self.repository_info_stale))
    }

    /// Polls every minute while there is something to fetch, rechecks every 15 minutes while
    /// stopped, and runs no timer otherwise.
    fn sync_periodic_refresh(&mut self, ctx: &mut ModelContext<Self>) {
        let interval = if self.has_polling_work() {
            Some(GITHUB_INFO_PERIODIC_REFRESH)
        } else if self.is_stopped() {
            Some(STOPPED_RECHECK_INTERVAL)
        } else {
            None
        };
        if self.periodic_refresh_handle.is_some()
            && Some(self.periodic_refresh_interval) == interval
        {
            return;
        }
        if let Some(handle) = self.periodic_refresh_handle.take() {
            handle.abort();
        }
        let Some(interval) = interval else {
            return;
        };
        self.periodic_refresh_interval = interval;
        self.periodic_refresh_handle = Some(ctx.spawn(
            async move {
                async_io::Timer::after(interval).await;
            },
            |me, _, ctx| {
                me.periodic_refresh_handle = None;
                me.on_timer(ctx);
            },
        ));
    }

    /// Fetches what is still pending, or rechecks a model with nothing left to fetch because a
    /// stop holds; a branch stop with repository info still pending keeps its branch stop.
    fn on_timer(&mut self, ctx: &mut ModelContext<Self>) {
        if self.has_polling_work() {
            self.on_periodic_refresh(ctx);
        } else {
            self.recheck(ctx);
        }
    }

    fn on_periodic_refresh(&mut self, ctx: &mut ModelContext<Self>) {
        self.fetch_pr_info(ctx);
        if self.repository_info.is_none() || self.repository_info_stale {
            self.fetch_repository_info(ctx);
        }
        self.sync_periodic_refresh(ctx);
    }

    /// PR info for the current branch.
    pub fn pr_info(&self) -> Option<&PrInfo> {
        self.pr_info.as_ref()
    }

    /// Repository info (name/owner) returned by `gh repo view`.
    pub fn repository_info(&self) -> Option<&RepositoryInfo> {
        self.repository_info.as_ref()
    }

    /// Whether a `gh pr view` fetch is currently in flight.
    pub fn is_refreshing_pr_info(&self) -> bool {
        self.refreshing_pr_info_abort_handle.is_some()
    }

    /// Manually trigger a PR-info refresh. Called after `gh`/`gt` commands
    /// complete, since those don't touch `.git/` so the filesystem watcher won't
    /// catch them, and from Code Review's refresh. Runs `gh` even after a stop,
    /// since the config watchers can miss the change that fixed it.
    pub fn refresh_pr_info(&mut self, ctx: &mut ModelContext<Self>) {
        if self.is_stopped() {
            self.recheck(ctx);
        } else {
            self.fetch_pr_info(ctx);
        }
    }

    /// Manually trigger a repository-info refresh; like [`Self::refresh_pr_info`],
    /// it runs `gh` even after a stop.
    pub fn refresh_repository_info(&mut self, ctx: &mut ModelContext<Self>) {
        if self.is_stopped() {
            self.recheck(ctx);
        } else {
            self.fetch_repository_info(ctx);
        }
    }

    fn fetch_pr_info(&mut self, ctx: &mut ModelContext<Self>) {
        if !self.can_fetch_pr() {
            return;
        }
        let Some(branch) = self.branch.clone() else {
            return;
        };
        // Branch changes abort in-flight fetches, so any handle
        // here is already for the current branch.
        if self.refreshing_pr_info_abort_handle.is_some() {
            return;
        }
        #[cfg(test)]
        if let Some(launched) = &mut self.launched {
            launched.push("pr");
            return;
        }
        let repo_path = self.repo_path.clone();
        #[cfg(feature = "local_tty")]
        let path_future = {
            // Use the shell's interactive PATH so `gh` can be found when Warp
            // was launched outside of a login shell, e.g. from the macOS GUI.
            LocalShellState::handle(ctx).update(ctx, |shell_state, ctx| {
                shell_state.get_interactive_path_env_var(ctx)
            })
        };
        #[cfg(not(feature = "local_tty"))]
        let path_future = futures::future::ready(None);
        let branch_for_callback = branch.clone();
        let abort_handle = ctx.spawn(
            async move {
                let path_env = path_future.await;
                let fetch = get_pr_for_branch(&repo_path, path_env.as_deref());
                let timeout = async_io::Timer::after(PR_INFO_FETCH_TIMEOUT);
                futures::pin_mut!(fetch);
                match futures::future::select(fetch, timeout).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right((_, _)) => {
                        Err(anyhow::anyhow!("PR info fetch timed out"))
                    }
                }
            },
            move |me, result, ctx| {
                me.refreshing_pr_info_abort_handle = None;
                me.handle_fetch_result(result, branch_for_callback, ctx);
            },
        );
        self.refreshing_pr_info_abort_handle = Some(abort_handle);
    }

    /// Fetch repository info (`gh repo view`). Branch-independent: kicked off
    /// on creation and after a config change, and retried by the periodic timer
    /// until it succeeds. Never called from the branch-change path, so switching
    /// branches does not trigger a `gh repo view`.
    fn fetch_repository_info(&mut self, ctx: &mut ModelContext<Self>) {
        // Guard against overlapping fetches.
        if self.unavailable.is_some() || self.repository_info_abort_handle.is_some() {
            return;
        }
        #[cfg(test)]
        if let Some(launched) = &mut self.launched {
            launched.push("repo");
            return;
        }
        let repo_path = self.repo_path.clone();
        #[cfg(feature = "local_tty")]
        let path_future = {
            // Use the shell's interactive PATH so `gh` can be found when Warp
            // was launched outside of a login shell, e.g. from the macOS GUI.
            LocalShellState::handle(ctx).update(ctx, |shell_state, ctx| {
                shell_state.get_interactive_path_env_var(ctx)
            })
        };
        #[cfg(not(feature = "local_tty"))]
        let path_future = futures::future::ready(None);
        self.repository_info_abort_handle = Some(ctx.spawn(
            async move {
                let path_env = path_future.await;
                let fetch = get_repository_info(&repo_path, path_env.as_deref());
                let timeout = async_io::Timer::after(REPOSITORY_INFO_FETCH_TIMEOUT);
                futures::pin_mut!(fetch);
                match futures::future::select(fetch, timeout).await {
                    futures::future::Either::Left((result, _)) => result,
                    futures::future::Either::Right((_, _)) => {
                        Err(anyhow::anyhow!("Repository info fetch timed out"))
                    }
                }
            },
            |me, result, ctx| {
                me.repository_info_abort_handle = None;
                me.handle_repository_info_result(result, ctx);
            },
        ));
    }

    fn handle_repository_info_result(
        &mut self,
        result: anyhow::Result<Option<RepositoryInfo>>,
        ctx: &mut ModelContext<Self>,
    ) {
        match result {
            Ok(repository_info) => {
                self.repository_info_stale = false;
                self.set_repository_info(repository_info, ctx);
            }
            Err(err) => match err.downcast_ref::<GhUnavailable>() {
                Some(&unavailable) if unavailable != GhUnavailable::BranchNotOnGitHub => {
                    if unavailable == GhUnavailable::NotLoggedIn {
                        Self::suppress_github_pr_default(ctx);
                    }
                    self.stop(unavailable, ctx);
                }
                _ => log::debug!("GitHubRepoModel: repository info load failed: {err}"),
            },
        }
        self.sync_periodic_refresh(ctx);
    }

    fn set_repository_info(
        &mut self,
        repository_info: Option<RepositoryInfo>,
        ctx: &mut ModelContext<Self>,
    ) {
        if self.repository_info != repository_info {
            self.repository_info = repository_info;
            ctx.emit(GitHubRepoEvent::RepositoryInfoChanged);
        }
    }

    /// Stops all `gh` calls until [`Self::recheck`].
    fn stop(&mut self, unavailable: GhUnavailable, ctx: &mut ModelContext<Self>) {
        log::debug!("GitHubRepoModel: not running gh until config changes: {unavailable}");
        self.unavailable = Some(unavailable);
        // A logged-out gh says nothing about the repo, so the last known name/owner stays.
        if unavailable == GhUnavailable::NotGitHub {
            self.set_repository_info(None, ctx);
        }
        if self.pr_info.take().is_some() {
            ctx.emit(GitHubRepoEvent::PrInfoChanged);
        }
    }

    fn handle_fetch_result(
        &mut self,
        result: anyhow::Result<Option<PrInfo>>,
        branch: String,
        ctx: &mut ModelContext<Self>,
    ) {
        match result {
            Ok(pr_info) => {
                Self::maybe_validate_github_pr_default(ctx);
                // Only emit when the updated branch is still current.
                if self.branch.as_deref() == Some(branch.as_str()) {
                    let changed = self.pr_info.as_ref() != pr_info.as_ref();
                    self.pr_info = pr_info;
                    if changed {
                        ctx.emit(GitHubRepoEvent::PrInfoChanged);
                    }
                }
            }
            Err(e) => match e.downcast_ref::<GhUnavailable>().copied() {
                Some(GhUnavailable::BranchNotOnGitHub) => {
                    if self.branch.as_deref() == Some(branch.as_str()) {
                        self.pr_unavailable_branch = Some(branch);
                    }
                }
                Some(GhUnavailable::NotGitHub) => {
                    // gh works; this repo just has no GitHub remote.
                    Self::maybe_validate_github_pr_default(ctx);
                    self.stop(GhUnavailable::NotGitHub, ctx);
                }
                Some(GhUnavailable::NotLoggedIn) => {
                    Self::suppress_github_pr_default(ctx);
                    self.stop(GhUnavailable::NotLoggedIn, ctx);
                }
                // Installing gh leaves no file to watch, so this keeps polling.
                None if is_gh_missing_error(&e.to_string()) => {
                    Self::suppress_github_pr_default(ctx);
                    if self.pr_info.take().is_some() {
                        ctx.emit(GitHubRepoEvent::PrInfoChanged);
                    }
                }
                // On transient errors, keep existing PR info to avoid
                // flashing the UI.
                None => {}
            },
        }
        self.sync_periodic_refresh(ctx);
    }

    fn suppress_github_pr_default(ctx: &mut ModelContext<Self>) {
        log::info!(
            "GitHubRepoModel: suppressing default PR chip due to deterministic gh setup error"
        );
        Self::maybe_suppress_github_pr_default(ctx);
    }

    fn maybe_suppress_github_pr_default(ctx: &mut ModelContext<Self>) {
        let current = *SessionSettings::as_ref(ctx).github_pr_chip_default_validation;
        if current != GithubPrPromptChipDefaultValidation::Suppressed {
            SessionSettings::handle(ctx).update(ctx, |settings, ctx| {
                report_if_error!(
                    settings
                        .github_pr_chip_default_validation
                        .set_value(GithubPrPromptChipDefaultValidation::Suppressed, ctx)
                );
            });
        }
    }

    fn maybe_validate_github_pr_default(ctx: &mut ModelContext<Self>) {
        let current = *SessionSettings::as_ref(ctx).github_pr_chip_default_validation;
        if current != GithubPrPromptChipDefaultValidation::Validated {
            SessionSettings::handle(ctx).update(ctx, |settings, ctx| {
                report_if_error!(
                    settings
                        .github_pr_chip_default_validation
                        .set_value(GithubPrPromptChipDefaultValidation::Validated, ctx)
                );
            });
        }
    }
}

#[cfg(test)]
impl LocalGitHubRepoModel {
    /// Inert constructor: no branch-tracking subscription, timers, or `gh`
    /// fetch, so tests stay deterministic and never spawn a real subprocess.
    /// Drive state via the `set_*_for_test` helpers.
    pub(crate) fn new_for_test(git_status: ModelHandle<GitRepoStatusModel>) -> Self {
        Self {
            repo_path: PathBuf::from("/test"),
            git_status,
            branch: None,
            pr_info: None,
            repository_info: None,
            refreshing_pr_info_abort_handle: None,
            repository_info_abort_handle: None,
            periodic_refresh_handle: None,
            periodic_refresh_interval: GITHUB_INFO_PERIODIC_REFRESH,
            repository_info_stale: false,
            unavailable: None,
            pr_unavailable_branch: None,
            launched: Some(Vec::new()),
        }
    }

    pub(crate) fn set_pr_info_for_test(
        &mut self,
        pr_info: Option<PrInfo>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.pr_info = pr_info;
        ctx.emit(GitHubRepoEvent::PrInfoChanged);
    }

    pub(crate) fn set_repository_info_for_test(
        &mut self,
        repository_info: Option<RepositoryInfo>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.repository_info = repository_info;
        ctx.emit(GitHubRepoEvent::RepositoryInfoChanged);
    }
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;

impl Drop for LocalGitHubRepoModel {
    fn drop(&mut self) {
        if let Some(h) = self.refreshing_pr_info_abort_handle.take() {
            h.abort();
        }
        if let Some(h) = self.repository_info_abort_handle.take() {
            h.abort();
        }
        if let Some(h) = self.periodic_refresh_handle.take() {
            h.abort();
        }
    }
}
