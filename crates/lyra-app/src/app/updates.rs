//! The Software Update card's state: checking GitHub for a newer Lyra, installing it, and
//! restarting into it.

use std::time::Duration;

use rune::Tx;

use super::{Lyra, Toast};
use crate::update::{self, Install, Release};

/// How often a long-running Lyra checks again.
const RECHECK_SECS: f64 = 12.0 * 60.0 * 60.0;

#[derive(Clone, Debug, Default)]
pub enum UpdateUi {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Installing(Release, crate::setup::Shared),
    /// Installed; takes effect after a restart.
    Ready(Release),
    Failed(String),
}

pub struct UpdateState {
    pub ui: UpdateUi,
    pub install: Install,
    /// `clock` of the next automatic check, when automatic checks are on.
    next_check: f64,
    /// The release a toast already announced, so a recheck does not repeat it.
    announced: Option<String>,
}

impl Default for UpdateState {
    fn default() -> Self {
        UpdateState {
            ui: UpdateUi::Idle,
            install: Install::Unmanaged,
            next_check: 0.0,
            announced: None,
        }
    }
}

impl Lyra {
    fn updates_enabled(&self) -> bool {
        !self.sync && !self.be.mock
    }

    pub(super) fn boot_updates(&mut self) {
        if !self.updates_enabled() {
            return;
        }
        self.update.install = Install::detect();
        log::info!("update: install kind {:?}", self.update.install);
        if self.auto_update_check {
            self.check_updates(false);
        }
    }

    /// The Check Now button.
    pub fn check_for_updates(&mut self) {
        self.check_updates(true);
    }

    /// Asks GitHub for the latest release. Does nothing while a check or install runs. An
    /// automatic check that fails stays quiet; a `manual` one shows why.
    fn check_updates(&mut self, manual: bool) {
        if !self.updates_enabled()
            || matches!(
                self.update.ui,
                UpdateUi::Checking | UpdateUi::Installing(..) | UpdateUi::Ready(_)
            )
        {
            return;
        }
        self.update.next_check = self.clock + RECHECK_SECS;
        self.update.ui = UpdateUi::Checking;
        self.spawn(
            "check for updates",
            |_| update::check(),
            move |s, result| {
                s.update.ui = match result {
                    Ok(Some(release)) => {
                        if s.update.announced.as_deref() != Some(release.version.as_str()) {
                            s.update.announced = Some(release.version.clone());
                            s.toast = Some(Toast {
                                text: format!(
                                    "Lyra {} is available. Update it in Settings.",
                                    release.version
                                ),
                                until: s.clock + 6.0,
                            });
                        }
                        UpdateUi::Available(release)
                    }
                    Ok(None) => UpdateUi::UpToDate,
                    Err(msg) if manual => UpdateUi::Failed(msg),
                    Err(msg) => {
                        log::info!("update check: {msg}");
                        UpdateUi::Idle
                    }
                };
                true
            },
        );
    }

    pub fn install_update(&mut self) {
        let UpdateUi::Available(release) = &self.update.ui else {
            return;
        };
        if !self.update.install.can_update() {
            return;
        }
        let release = release.clone();
        let install = self.update.install.clone();
        let progress = crate::setup::Shared::default();
        self.update.ui = UpdateUi::Installing(release.clone(), progress.clone());
        self.spawn(
            "install update",
            move |_| update::apply(&release, &install, &progress).map(|()| release),
            |s, result| {
                s.update.ui = match result {
                    Ok(release) => UpdateUi::Ready(release),
                    Err(msg) => UpdateUi::Failed(msg),
                };
                true
            },
        );
    }

    /// Starts the installed release and quits this one.
    pub fn restart_for_update(&mut self, tx: &mut Tx) {
        match update::start_updated(&self.update.install) {
            Ok(()) => tx.quit(),
            Err(msg) => self.update.ui = UpdateUi::Failed(msg),
        }
    }

    pub fn toggle_auto_update_check(&mut self) {
        self.auto_update_check = !self.auto_update_check;
        if self.auto_update_check && matches!(self.update.ui, UpdateUi::Idle) {
            self.check_updates(false);
        }
        self.save_soon();
    }

    /// Redraws the download progress and runs the periodic check.
    pub fn tick_updates(&mut self, tx: &mut Tx) -> bool {
        if let UpdateUi::Installing(..) = self.update.ui {
            tx.wake_after(Duration::from_millis(200));
            return true;
        }
        if self.auto_update_check
            && self.updates_enabled()
            && self.update.next_check > 0.0
            && self.clock >= self.update.next_check
        {
            self.check_updates(false);
            return true;
        }
        false
    }
}
