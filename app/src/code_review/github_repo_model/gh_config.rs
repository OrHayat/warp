//! Watches the `gh` CLI's config directory.
//!
//! Whether `gh` treats a remote as GitHub depends on the hosts listed in its config
//! (`hosts.yml`), which every `gh auth login` and `gh auth logout` rewrites. Repos that
//! `gh` cannot serve re-check on a change here instead of polling.

use std::path::{Path, PathBuf};
use std::time::Duration;

use notify_debouncer_full::notify::{RecursiveMode, WatchFilter};
use warpui::{Entity, ModelContext, ModelHandle, SingletonEntity};
use watcher::{BulkFilesystemWatcher, BulkFilesystemWatcherEvent};

use crate::ai::agent_sdk::driver::git_credentials::gh_config_dir;

const GH_CONFIG_WATCHER_DEBOUNCE: Duration = Duration::from_millis(300);

/// Emitted when anything in `gh`'s config directory changes.
pub struct GhConfigChanged;

/// App-wide watch on `gh`'s config directory. The directory is watched rather than
/// `hosts.yml`, since `gh` replaces the file by renaming; when the directory does not
/// exist yet, its nearest existing ancestor is watched until it appears.
pub struct GhConfigWatcher {
    dir: Option<PathBuf>,
    watched: Option<PathBuf>,
    watcher: ModelHandle<BulkFilesystemWatcher>,
}

impl GhConfigWatcher {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        // Warp's own environment is the one its `gh` child processes inherit. A relative
        // `GH_CONFIG_DIR` resolves against each repo, so there is no single directory to watch.
        let dir = dirs::home_dir()
            .map(|home| gh_config_dir(&home))
            .filter(|dir| dir.is_absolute());
        let watcher =
            ctx.add_model(|ctx| BulkFilesystemWatcher::new(GH_CONFIG_WATCHER_DEBOUNCE, ctx));
        Self::with_watcher(dir, watcher, ctx)
    }

    #[cfg(test)]
    pub fn new_for_test(dir: PathBuf, ctx: &mut ModelContext<Self>) -> Self {
        let watcher = ctx.add_model(|_| BulkFilesystemWatcher::new_for_test());
        Self::with_watcher(Some(dir), watcher, ctx)
    }

    fn with_watcher(
        dir: Option<PathBuf>,
        watcher: ModelHandle<BulkFilesystemWatcher>,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        ctx.subscribe_to_model(&watcher, |me, _, event, ctx| {
            if me.handle_fs_event(event, ctx) {
                ctx.emit(GhConfigChanged);
            }
        });
        let mut model = Self {
            dir,
            watched: None,
            watcher,
        };
        model.watch(ctx);
        model
    }

    /// Whether the config directory itself is watched, rather than an ancestor.
    pub fn is_watching_dir(&self) -> bool {
        self.watched.is_some() && self.watched == self.dir
    }

    /// Watches the config directory, or its nearest existing ancestor while it is missing.
    fn watch(&mut self, ctx: &mut ModelContext<Self>) {
        let Some(dir) = &self.dir else {
            return;
        };
        let target = dir
            .ancestors()
            .find(|path| path.is_dir())
            .map(Path::to_path_buf);
        if target == self.watched {
            return;
        }
        let previous = std::mem::replace(&mut self.watched, target.clone());
        self.watcher.update(ctx, |watcher, _| {
            if let Some(previous) = previous {
                std::mem::drop(watcher.unregister_path(&previous));
            }
            if let Some(target) = target {
                std::mem::drop(watcher.register_path(
                    &target,
                    WatchFilter::accept_all(),
                    RecursiveMode::NonRecursive,
                ));
            }
        });
    }

    /// Returns whether `gh`'s config may have changed. Events on an ancestor only
    /// matter once the config directory has appeared.
    fn handle_fs_event(
        &mut self,
        _event: &BulkFilesystemWatcherEvent,
        ctx: &mut ModelContext<Self>,
    ) -> bool {
        let was_watching_dir = self.is_watching_dir();
        self.watch(ctx);
        was_watching_dir || self.is_watching_dir()
    }
}

impl Entity for GhConfigWatcher {
    type Event = GhConfigChanged;
}

impl SingletonEntity for GhConfigWatcher {}

#[cfg(test)]
#[path = "gh_config_tests.rs"]
mod tests;
