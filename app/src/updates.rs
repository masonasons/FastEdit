//! Help > Check for Updates and the startup check, through accessware's
//! ship-shape. Releases come from this repo's GitHub releases: the rolling
//! `latest` pre-release (Development builds, compared by commit) or
//! version tags (Stable). Every download is checked against the minisign
//! public key below before anything is installed; the matching secret key
//! lives only in the repo's CI secrets (`cargo xtask keygen`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ship_shape::ui::{self, CheckTrigger};
use ship_shape::{InstallKind, UpdateChannel, UpdateCheckOutcome, UpdaterConfig};
use wxdragon::prelude::*;

use crate::state::with;

const REPO: &str = "masonasons/FastEdit";
const PUBLIC_KEY: &str = "RWQqAsNrbvupWzAPDjQ1rFm6vGQBvXw7FIndNW95g0sfBs1z60XOMpuD";

/// Which builds to offer (Settings > Updates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Channel {
    /// Every commit on main (the `latest` pre-release).
    #[default]
    Development,
    /// Tagged releases only.
    Stable,
}

impl Channel {
    pub const ALL: [Channel; 2] = [Channel::Development, Channel::Stable];

    pub fn key(self) -> &'static str {
        match self {
            Channel::Development => "dev",
            Channel::Stable => "stable",
        }
    }

    pub fn from_key(k: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == k)
    }

    pub fn label(self) -> &'static str {
        match self {
            Channel::Development => "Development builds (every change)",
            Channel::Stable => "Stable releases",
        }
    }

    fn ship_shape(self) -> UpdateChannel {
        match self {
            Channel::Development => UpdateChannel::Dev,
            Channel::Stable => UpdateChannel::Stable,
        }
    }
}

/// The running build's commit, as the release notes list it.
pub const COMMIT: &str = env!("FASTEDIT_SHORT_HASH");

fn config() -> Arc<UpdaterConfig> {
    // Windows and Linux ship a portable archive (the exe or binary on its
    // own); on macOS ship-shape always uses the dmg.
    Arc::new(
        UpdaterConfig::new(REPO, "FastEdit", "FastEdit", PUBLIC_KEY, env!("CARGO_PKG_VERSION"))
            .with_commit(COMMIT)
            .with_install_kind(InstallKind::Portable),
    )
}

/// Set once an update is installing: FastEdit is about to be closed for it
/// and unsaved sounds have already been dealt with.
static INSTALLING: AtomicBool = AtomicBool::new(false);
/// A check is running (ours, before ship-shape's own).
static CHECKING: AtomicBool = AtomicBool::new(false);

/// True while FastEdit is closing to install an update (the close handler
/// then doesn't ask about unsaved sounds again).
pub fn installing() -> bool {
    INSTALLING.load(Ordering::SeqCst)
}

/// Start a check in the background. `manual` (Help > Check for Updates)
/// also reports "up to date" and errors; the startup check only speaks up
/// when there is an update.
///
/// Installing closes FastEdit, and ship-shape ends the process 15 seconds
/// after asking it to quit, too soon to answer "Save changes?" prompts
/// safely. So when an update is found, unsaved sounds are dealt with first
/// (save, keep unsaved, or cancel), and only then does ship-shape offer
/// the update, download and verify it, close FastEdit and relaunch.
pub fn check(channel: Channel, manual: bool) {
    // A build from outside a git checkout can't compare commits.
    if channel == Channel::Development && COMMIT == "unknown" && !manual {
        return;
    }
    if CHECKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let config = config();
    std::thread::spawn(move || {
        let found = matches!(
            ship_shape::check_for_updates(&config, channel.ship_shape()),
            Ok(UpdateCheckOutcome::UpdateAvailable(_))
        );
        wxdragon::call_after(Box::new(move || {
            CHECKING.store(false, Ordering::SeqCst);
            on_checked(config, channel, manual, found);
        }));
        wxdragon::wake_up_idle();
    });
}

fn on_checked(config: Arc<UpdaterConfig>, channel: Channel, manual: bool, found: bool) {
    let Some(frame) = with(|s| s.frame) else { return };
    if !found {
        // Let ship-shape say "up to date" or what went wrong.
        if manual {
            ui::run_update_check(config, &frame, channel.ship_shape(), CheckTrigger::Manual);
        }
        return;
    }
    if with(|s| s.any_modified()) == Some(true) {
        let msg = "A FastEdit update is available. Installing it closes FastEdit, so you'll be asked \
                   about each sound with unsaved changes first.";
        let r = MessageDialog::builder(&frame, msg, "Update available")
            .with_style(MessageDialogStyle::OK | MessageDialogStyle::Cancel |MessageDialogStyle::IconInformation)
            .build()
            .show_modal();
        if r != ID_OK || !crate::state::confirm_discard_all() {
            with(|s| s.say("Update not installed"));
            return;
        }
    }
    let trigger = if manual { CheckTrigger::Manual } else { CheckTrigger::Automatic };
    ui::run_update_check_with_exit_handler(config, &frame, channel.ship_shape(), trigger, || {
        INSTALLING.store(true, Ordering::SeqCst);
        if let Some(frame) = with(|s| s.frame) {
            frame.close(true);
        }
        if let Some(app) = wxdragon::app::get_app_instance() {
            app.exit_main_loop();
        }
    });
}

/// After the frame is first shown: Windows doesn't let a relaunched app
/// take the foreground by itself.
pub fn after_show(frame: &Frame) {
    ui::bring_to_front_after_update(frame);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_keys_round_trip() {
        for c in Channel::ALL {
            assert_eq!(Channel::from_key(c.key()), Some(c));
        }
        assert_eq!(Channel::from_key("nightly"), None);
    }

    #[test]
    fn commit_is_a_short_hash_or_unknown() {
        assert!(COMMIT == "unknown" || (COMMIT.len() == 7 && COMMIT.chars().all(|c| c.is_ascii_hexdigit())));
    }

    #[test]
    fn public_key_is_a_minisign_key() {
        // "RW" + base64 of 42 bytes (algorithm, key id, Ed25519 key).
        assert!(PUBLIC_KEY.starts_with("RW"));
        assert_eq!(PUBLIC_KEY.len(), 56);
    }
}
