//! Open remote files in the OS default application, watch the managed local temp
//! copy for saves, and prompt (or auto-upload) to sync changes back to the server.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

use gpui_component::dialog::CancelDialog;

use super::*;
use crate::i18n::Message;
use crate::ssh_sftp::external_edit::{
    ExternalEditFile, download_for_external_edit, file_fingerprint, upload_external_edit,
};

const POLL_INTERVAL: Duration = Duration::from_millis(600);
const SETTLE_DELAY: Duration = Duration::from_millis(250);

#[derive(Debug, PartialEq, Eq)]
enum ChangeAction {
    None,
    Prompt,
    AutoUpload,
}

struct ExternalEditSession {
    destination: String,
    remote_path: String,
    canonical_remote_path: String,
    name: String,
    local_path: PathBuf,
    temp_dir: Arc<TempDir>,
    permissions: Option<u32>,
    last_synced_hash: [u8; 32],
    last_prompted_hash: [u8; 32],
    last_observed_meta: Option<(u64, Option<SystemTime>)>,
    auto_upload: bool,
    prompt_open: bool,
    uploading: bool,
    watcher: Option<gpui::Task<()>>,
}

impl ExternalEditSession {
    fn decide_change(
        &mut self,
        new_hash: [u8; 32],
        new_size: u64,
        new_modified: Option<SystemTime>,
    ) -> ChangeAction {
        self.last_observed_meta = Some((new_size, new_modified));
        if self.prompt_open || self.uploading {
            return ChangeAction::None;
        }
        if new_hash == self.last_synced_hash {
            return ChangeAction::None;
        }
        if self.auto_upload {
            return ChangeAction::AutoUpload;
        }
        if new_hash == self.last_prompted_hash {
            return ChangeAction::None;
        }
        self.prompt_open = true;
        self.last_prompted_hash = new_hash;
        ChangeAction::Prompt
    }
}

/// Keep the local copy alive through the OS launch, even if the window closes.
enum EditCopy {
    Watched { path: PathBuf, _directory: Arc<TempDir> },
    Downloaded { file: ExternalEditFile, directory: Arc<TempDir>, replaces: Option<u64> },
}

impl AsRef<Path> for EditCopy {
    fn as_ref(&self) -> &Path {
        match self {
            Self::Watched { path, .. } => path,
            Self::Downloaded { file, .. } => &file.local_path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LocalCopyState {
    Missing,
    Clean,
    PreserveLocal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReopenDecision {
    ReuseWatched,
    ReplaceWithDownloaded,
}

struct ExistingEditProbe {
    id: u64,
    local_path: PathBuf,
    directory: Arc<TempDir>,
    last_synced_hash: [u8; 32],
    busy: bool,
}

#[derive(Clone, Debug)]
struct SessionSyncSnapshot {
    last_synced_hash: [u8; 32],
    canonical_remote_path: String,
    permissions: Option<u32>,
    busy: bool,
}

impl SessionSyncSnapshot {
    fn matches_downloaded(&self, downloaded: &ExternalEditFile) -> bool {
        self.last_synced_hash == downloaded.sha256
            && self.canonical_remote_path == downloaded.canonical_remote_path
            && self.permissions == downloaded.permissions
    }
}

fn inspect_local_copy(path: &Path, last_synced_hash: [u8; 32]) -> LocalCopyState {
    match file_fingerprint(path) {
        Ok((hash, _, _)) if hash == last_synced_hash => LocalCopyState::Clean,
        Ok(_) => LocalCopyState::PreserveLocal,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
            ) =>
        {
            LocalCopyState::Missing
        },
        Err(_) => LocalCopyState::PreserveLocal,
    }
}

fn should_reuse_before_download(busy: bool, local_state: &LocalCopyState) -> bool {
    match local_state {
        LocalCopyState::Missing => false,
        LocalCopyState::PreserveLocal => true,
        LocalCopyState::Clean => busy,
    }
}

fn decide_reopen_after_download(
    local_state: &LocalCopyState,
    current: &SessionSyncSnapshot,
    downloaded: &ExternalEditFile,
) -> ReopenDecision {
    if should_reuse_before_download(current.busy, local_state) {
        return ReopenDecision::ReuseWatched;
    }
    if *local_state == LocalCopyState::Clean && current.matches_downloaded(downloaded) {
        ReopenDecision::ReuseWatched
    } else {
        ReopenDecision::ReplaceWithDownloaded
    }
}

#[derive(Default)]
pub(super) struct ExternalEditManager {
    next_id: u64,
    sessions: HashMap<u64, ExternalEditSession>,
    in_flight: HashSet<(String, String)>,
}

impl ExternalEditManager {
    fn allocate_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn session_probe(&self, destination: &str, remote_path: &str) -> Option<ExistingEditProbe> {
        self.sessions
            .iter()
            .find(|(_, session)| {
                session.destination == destination && session.remote_path == remote_path
            })
            .map(|(&id, session)| ExistingEditProbe {
                id,
                local_path: session.local_path.clone(),
                directory: session.temp_dir.clone(),
                last_synced_hash: session.last_synced_hash,
                busy: session.prompt_open || session.uploading,
            })
    }

    fn session_snapshot(&self, id: u64) -> Option<SessionSyncSnapshot> {
        self.sessions.get(&id).map(|session| SessionSyncSnapshot {
            last_synced_hash: session.last_synced_hash,
            canonical_remote_path: session.canonical_remote_path.clone(),
            permissions: session.permissions,
            busy: session.prompt_open || session.uploading,
        })
    }

    /// Remove prior watched sessions for the same remote file (or explicit id) and
    /// return their temp directories so callers can drop them off the UI thread.
    fn take_replaced_directories(
        &mut self,
        destination: &str,
        remote_path: &str,
        replaces: Option<u64>,
    ) -> Vec<Arc<TempDir>> {
        let stale_ids: Vec<u64> = self
            .sessions
            .iter()
            .filter_map(|(&id, session)| {
                let matches = replaces == Some(id)
                    || (session.destination == destination && session.remote_path == remote_path);
                matches.then_some(id)
            })
            .collect();
        stale_ids
            .into_iter()
            .filter_map(|id| self.sessions.remove(&id).map(|session| session.temp_dir))
            .collect()
    }
}

impl NebulaWorkspace {
    /// Download a remote file into a managed temporary folder, launch it with the
    /// system default application, and monitor it for saves to offer uploading back.
    pub(super) fn open_remote_file_with_default_app(
        &mut self,
        entry: SftpEntry,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if entry.is_parent || entry.kind == SftpEntryKind::Directory {
            return;
        }
        let destination = self.remote_browser.destination.clone();
        if destination.is_empty() {
            return;
        }
        let language = crate::gpui_shell::config::ui_language(cx);

        let remote_path = crate::ssh_sftp::normalize_remote_path("/", &entry.path);
        let key = (destination.clone(), remote_path.clone());
        if !self.remote_browser.external_edits.in_flight.insert(key.clone()) {
            return;
        }

        let existing = self.remote_browser.external_edits.session_probe(&destination, &remote_path);
        if existing.is_none() {
            crate::gpui_shell::toast::toast(
                window,
                cx,
                crate::display::ToastKind::Info,
                language
                    .format(Message::RemoteOpenWithDefaultDownloading, &[("name", &entry.name)]),
            );
        }
        let executor = cx.background_executor().clone();
        let entry_name = entry.name.clone();

        cx.spawn_in(window, async move |this, cx| {
            let mut existing_to_check = None;
            let mut immediate_reuse = None;
            let mut replaces = None;

            if let Some(probe) = existing {
                replaces = Some(probe.id);
                let probe_path = probe.local_path.clone();
                let synced_hash = probe.last_synced_hash;
                let local_state = executor
                    .spawn(async move { inspect_local_copy(&probe_path, synced_hash) })
                    .await;
                if should_reuse_before_download(probe.busy, &local_state) {
                    immediate_reuse = Some(EditCopy::Watched {
                        path: probe.local_path,
                        _directory: probe.directory,
                    });
                } else if local_state == LocalCopyState::Clean {
                    existing_to_check = Some(probe);
                }
            }

            let prepared = if let Some(copy) = immediate_reuse {
                Ok(copy)
            } else {
                if replaces.is_some() {
                    if this.upgrade().is_none() {
                        return;
                    }
                    let toast_name = entry_name.clone();
                    let _ = this.update_in(cx, |_, window, cx| {
                        let language = crate::gpui_shell::config::ui_language(cx);
                        crate::gpui_shell::toast::toast(
                            window,
                            cx,
                            crate::display::ToastKind::Info,
                            language.format(
                                Message::RemoteOpenWithDefaultDownloading,
                                &[("name", &toast_name)],
                            ),
                        );
                    });
                }

                let download_destination = destination.clone();
                let download_remote_path = remote_path.clone();
                let downloaded = remote_call(move || async move {
                    let directory = tempfile::Builder::new()
                        .prefix("pebrel-sftp-edit-")
                        .tempdir()
                        .map_err(|error| error.to_string())?;
                    let file = download_for_external_edit(
                        &download_destination,
                        &download_remote_path,
                        directory.path(),
                    )
                    .await?;
                    Ok((file, Arc::new(directory)))
                })
                .await
                .unwrap_or_else(|| {
                    Err(language.text(Message::FilesRemoteConnectionUnavailable).to_owned())
                });

                // A download can finish after the workspace has been destroyed.
                if this.upgrade().is_none() {
                    if let Ok((_, directory)) = downloaded {
                        executor
                            .spawn(async move {
                                drop(directory);
                            })
                            .detach();
                    }
                    return;
                }

                match downloaded {
                    Ok((file, directory)) => {
                        if let Some(probe) = existing_to_check {
                            let current = this
                                .update(cx, |workspace, _| {
                                    workspace
                                        .remote_browser
                                        .external_edits
                                        .session_snapshot(probe.id)
                                })
                                .ok()
                                .flatten();
                            if let Some(current) = current {
                                let probe_path = probe.local_path.clone();
                                let synced_hash = current.last_synced_hash;
                                let local_state = executor
                                    .spawn(
                                        async move { inspect_local_copy(&probe_path, synced_hash) },
                                    )
                                    .await;
                                match decide_reopen_after_download(&local_state, &current, &file) {
                                    ReopenDecision::ReuseWatched => {
                                        executor
                                            .spawn(async move {
                                                drop(directory);
                                            })
                                            .detach();
                                        Ok(EditCopy::Watched {
                                            path: probe.local_path,
                                            _directory: probe.directory,
                                        })
                                    },
                                    ReopenDecision::ReplaceWithDownloaded => {
                                        Ok(EditCopy::Downloaded {
                                            file,
                                            directory,
                                            replaces: Some(probe.id),
                                        })
                                    },
                                }
                            } else {
                                Ok(EditCopy::Downloaded { file, directory, replaces: None })
                            }
                        } else {
                            Ok(EditCopy::Downloaded { file, directory, replaces })
                        }
                    },
                    Err(error) => Err(error),
                }
            };

            // A download or local check can finish after the workspace has been destroyed.
            if this.upgrade().is_none() {
                if let Ok(copy) = prepared {
                    executor
                        .spawn(async move {
                            drop(copy);
                        })
                        .detach();
                }
                return;
            }
            let opened = match prepared {
                Ok(copy) => crate::platform::file_manager::open_owned(copy)
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error),
            };

            let _ = this.update_in(cx, |workspace, window, cx| {
                workspace.remote_browser.external_edits.in_flight.remove(&key);
                let language = crate::gpui_shell::config::ui_language(cx);
                let (kind, message) = match opened {
                    Ok(copy) => {
                        if let EditCopy::Downloaded { file, directory, replaces } = copy {
                            let stale_dirs =
                                workspace.remote_browser.external_edits.take_replaced_directories(
                                    &file.destination,
                                    &file.remote_path,
                                    replaces,
                                );
                            if !stale_dirs.is_empty() {
                                cx.background_executor()
                                    .spawn(async move {
                                        drop(stale_dirs);
                                    })
                                    .detach();
                            }
                            let id = workspace.remote_browser.external_edits.allocate_id();
                            workspace
                                .register_external_edit_session(id, directory, file, window, cx);
                        }
                        (
                            crate::display::ToastKind::Info,
                            language.format(
                                Message::RemoteOpenWithDefaultWatching,
                                &[("name", &entry_name)],
                            ),
                        )
                    },
                    Err(error) => (
                        crate::display::ToastKind::Warning,
                        language.format(
                            Message::RemoteOpenWithDefaultFailed,
                            &[("name", &entry_name), ("error", &error)],
                        ),
                    ),
                };
                crate::gpui_shell::toast::toast(window, cx, kind, message);
            });
        })
        .detach();
    }

    fn register_external_edit_session(
        &mut self,
        id: u64,
        temp_dir: Arc<TempDir>,
        file: ExternalEditFile,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let local_path = file.local_path.clone();
        let initial_meta = Some((file.size, file.modified));
        let session = ExternalEditSession {
            destination: file.destination,
            remote_path: file.remote_path,
            canonical_remote_path: file.canonical_remote_path,
            name: file.name,
            local_path: file.local_path,
            temp_dir,
            permissions: file.permissions,
            last_synced_hash: file.sha256,
            last_prompted_hash: file.sha256,
            last_observed_meta: initial_meta,
            auto_upload: false,
            prompt_open: false,
            uploading: false,
            watcher: None,
        };
        self.remote_browser.external_edits.sessions.insert(id, session);

        let executor = cx.background_executor().clone();
        let watcher = cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(POLL_INTERVAL).await;
                let state = this
                    .update(cx, |workspace, _| {
                        workspace.remote_browser.external_edits.sessions.get(&id).map(|session| {
                            (session.prompt_open || session.uploading, session.last_observed_meta)
                        })
                    })
                    .ok()
                    .flatten();
                let Some((paused, observed)) = state else {
                    break;
                };
                if paused {
                    continue;
                }
                let probe_path = local_path.clone();
                let current_meta = executor
                    .spawn(async move {
                        let meta = std::fs::metadata(&probe_path).ok()?;
                        meta.is_file().then(|| (meta.len(), meta.modified().ok()))
                    })
                    .await;
                let Some(current_meta) = current_meta else {
                    continue;
                };
                if observed == Some(current_meta) {
                    continue;
                }
                // Wait briefly so editors that truncate-then-write or atomic-rename finish.
                executor.timer(SETTLE_DELAY).await;
                let settle_path = local_path.clone();
                let settled = executor
                    .spawn(async move {
                        let meta = std::fs::metadata(&settle_path).ok()?;
                        if !meta.is_file() {
                            return None;
                        }
                        let after = (meta.len(), meta.modified().ok());
                        if after != current_meta {
                            return None;
                        }
                        file_fingerprint(&settle_path).ok()
                    })
                    .await;
                let Some((new_hash, new_size, new_modified)) = settled else {
                    continue;
                };
                let alive = this
                    .update_in(cx, |workspace, window, cx| {
                        workspace.handle_external_edit_change(
                            id,
                            new_hash,
                            new_size,
                            new_modified,
                            window,
                            cx,
                        );
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });
        if let Some(session) = self.remote_browser.external_edits.sessions.get_mut(&id) {
            session.watcher = Some(watcher);
        }
    }

    fn handle_external_edit_change(
        &mut self,
        id: u64,
        new_hash: [u8; 32],
        new_size: u64,
        new_modified: Option<SystemTime>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(session) = self.remote_browser.external_edits.sessions.get_mut(&id) else {
            return;
        };
        match session.decide_change(new_hash, new_size, new_modified) {
            ChangeAction::None => {},
            ChangeAction::AutoUpload => {
                self.upload_external_edit_session(id, window, cx);
            },
            ChangeAction::Prompt => {
                self.open_external_edit_sync_dialog(id, new_size, window, cx);
            },
        }
    }

    fn open_external_edit_sync_dialog(
        &mut self,
        id: u64,
        new_size: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(session) = self.remote_browser.external_edits.sessions.get(&id) else {
            return;
        };
        let name = session.name.clone();
        let destination = session.destination.clone();
        let remote_path = session.remote_path.clone();
        let size_label = format_transfer_bytes(new_size);
        let language = workspace_ui_language();
        let workspace = cx.entity().downgrade();

        window.open_dialog(cx, move |dialog, window, _cx| {
            let ignore_workspace = workspace.clone();
            let always_workspace = workspace.clone();
            let upload_workspace = workspace.clone();
            let cancel_workspace = workspace.clone();

            let footer = DialogFooter::new()
                .child(
                    Button::new("sftp-external-sync-ignore")
                        .label(language.text(Message::RemoteExternalSyncIgnore))
                        .on_click(move |_, window, cx| {
                            if let Some(workspace) = ignore_workspace.upgrade() {
                                let _ = workspace.update(cx, |workspace, _| {
                                    if let Some(session) = workspace
                                        .remote_browser
                                        .external_edits
                                        .sessions
                                        .get_mut(&id)
                                    {
                                        session.prompt_open = false;
                                    }
                                });
                            }
                            window.dispatch_action(Box::new(CancelDialog), cx);
                        }),
                )
                .child(div().flex_1())
                .child(
                    Button::new("sftp-external-sync-always")
                        .label(language.text(Message::RemoteExternalSyncAlways))
                        .on_click(move |_, window, cx| {
                            if let Some(workspace) = always_workspace.upgrade() {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    if let Some(session) = workspace
                                        .remote_browser
                                        .external_edits
                                        .sessions
                                        .get_mut(&id)
                                    {
                                        session.prompt_open = false;
                                        session.auto_upload = true;
                                    }
                                    workspace.upload_external_edit_session(id, window, cx);
                                });
                            }
                            window.dispatch_action(Box::new(CancelDialog), cx);
                        }),
                )
                .child(
                    Button::new("sftp-external-sync-upload")
                        .label(language.text(Message::RemoteExternalSyncUpload))
                        .primary()
                        .on_click(move |_, window, cx| {
                            if let Some(workspace) = upload_workspace.upgrade() {
                                let _ = workspace.update(cx, |workspace, cx| {
                                    if let Some(session) = workspace
                                        .remote_browser
                                        .external_edits
                                        .sessions
                                        .get_mut(&id)
                                    {
                                        session.prompt_open = false;
                                    }
                                    workspace.upload_external_edit_session(id, window, cx);
                                });
                            }
                            window.dispatch_action(Box::new(CancelDialog), cx);
                        }),
                );

            let body = language.format(
                Message::RemoteExternalSyncBody,
                &[
                    ("name", &name),
                    ("size", &size_label),
                    ("destination", &destination),
                    ("path", &remote_path),
                ],
            );

            center_modal_dialog(dialog, window, 190.0)
                .close_button(false)
                .overlay_closable(true)
                .on_cancel(move |_, _, cx| {
                    if let Some(workspace) = cancel_workspace.upgrade() {
                        let _ = workspace.update(cx, |workspace, _| {
                            if let Some(session) =
                                workspace.remote_browser.external_edits.sessions.get_mut(&id)
                            {
                                session.prompt_open = false;
                            }
                        });
                    }
                    true
                })
                .title(
                    div()
                        .text_lg()
                        .font_semibold()
                        .child(language.text(Message::RemoteExternalSyncTitle)),
                )
                .footer(footer)
                .child(div().w_full().text_sm().child(body))
        });
    }

    fn upload_external_edit_session(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(session) = self.remote_browser.external_edits.sessions.get_mut(&id) else {
            return;
        };
        if session.uploading {
            return;
        }
        session.uploading = true;
        let destination = session.destination.clone();
        let canonical = session.canonical_remote_path.clone();
        let remote_path = session.remote_path.clone();
        let local_path = session.local_path.clone();
        let permissions = session.permissions;
        let name = session.name.clone();

        cx.spawn_in(window, async move |this, cx| {
            let uploaded = remote_call(move || async move {
                upload_external_edit(&destination, &canonical, &local_path, permissions).await
            })
            .await;

            let _ = this.update_in(cx, |workspace, window, cx| {
                let language = crate::gpui_shell::config::ui_language(cx);
                let Some(session) = workspace.remote_browser.external_edits.sessions.get_mut(&id)
                else {
                    return;
                };
                session.uploading = false;
                let session_destination = session.destination.clone();
                match uploaded {
                    Some(Ok((hash, size, modified))) => {
                        session.last_synced_hash = hash;
                        session.last_prompted_hash = hash;
                        session.last_observed_meta = Some((size, modified));
                        crate::gpui_shell::toast::toast(
                            window,
                            cx,
                            crate::display::ToastKind::Success,
                            language
                                .format(Message::RemoteExternalSyncUploaded, &[("name", &name)]),
                        );
                        // Refresh the remote listing if the user is still viewing the file's parent dir.
                        let parent = remote_path
                            .rsplit_once('/')
                            .map(|(dir, _)| if dir.is_empty() { "/" } else { dir })
                            .unwrap_or("/");
                        if workspace.remote_browser.destination == session_destination
                            && workspace.remote_browser.path == parent
                            && !workspace.remote_browser.loading
                        {
                            workspace.remote_refresh(cx);
                        }
                    },
                    Some(Err(error)) => {
                        crate::gpui_shell::toast::toast(
                            window,
                            cx,
                            crate::display::ToastKind::Warning,
                            language.format(
                                Message::RemoteExternalSyncFailed,
                                &[("name", &name), ("error", &error)],
                            ),
                        );
                    },
                    None => {
                        crate::gpui_shell::toast::toast(
                            window,
                            cx,
                            crate::display::ToastKind::Warning,
                            language.format(
                                Message::RemoteExternalSyncFailed,
                                &[
                                    ("name", &name),
                                    (
                                        "error",
                                        language.text(Message::FilesRemoteConnectionUnavailable),
                                    ),
                                ],
                            ),
                        );
                    },
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session(temp_dir: Arc<TempDir>) -> ExternalEditSession {
        ExternalEditSession {
            destination: "dev@host".to_owned(),
            remote_path: "/srv/app.conf".to_owned(),
            canonical_remote_path: "/srv/app.conf".to_owned(),
            name: "app.conf".to_owned(),
            local_path: temp_dir.path().join("app.conf"),
            temp_dir,
            permissions: Some(0o644),
            last_synced_hash: [1u8; 32],
            last_prompted_hash: [1u8; 32],
            last_observed_meta: Some((10, None)),
            auto_upload: false,
            prompt_open: false,
            uploading: false,
            watcher: None,
        }
    }

    fn test_downloaded(
        temp_dir: &TempDir,
        bytes: &[u8],
        canonical_remote_path: &str,
        permissions: Option<u32>,
    ) -> ExternalEditFile {
        let local_path = temp_dir.path().join("app.conf");
        std::fs::write(&local_path, bytes).unwrap();
        let (sha256, size, modified) = file_fingerprint(&local_path).unwrap();
        ExternalEditFile {
            destination: "dev@host".to_owned(),
            remote_path: "/srv/app.conf".to_owned(),
            canonical_remote_path: canonical_remote_path.to_owned(),
            name: "app.conf".to_owned(),
            local_path,
            permissions,
            sha256,
            size,
            modified,
        }
    }

    #[test]
    fn reopening_keeps_the_edited_copy_alive_through_window_close() {
        let directory = Arc::new(tempfile::tempdir().unwrap());
        let session = test_session(directory);
        let path = session.local_path.clone();
        std::fs::write(&path, b"local edits awaiting upload").unwrap();
        let mut edits = ExternalEditManager::default();
        edits.sessions.insert(1, session);
        assert!(edits.session_probe("other@host", "/srv/app.conf").is_none());
        let probe = edits.session_probe("dev@host", "/srv/app.conf").unwrap();
        let state = inspect_local_copy(&probe.local_path, probe.last_synced_hash);
        assert_eq!(state, LocalCopyState::PreserveLocal);
        assert!(should_reuse_before_download(probe.busy, &state));
        let copy = EditCopy::Watched { path: probe.local_path, _directory: probe.directory };
        drop(edits);
        assert_eq!(copy.as_ref(), path);
        assert_eq!(std::fs::read(copy.as_ref()).unwrap(), b"local edits awaiting upload");
        drop(copy);
        assert!(!path.exists());
    }

    #[test]
    fn reopening_clean_copy_replaces_session_when_remote_changes() {
        let old_dir = Arc::new(tempfile::tempdir().unwrap());
        let old_dir_path = old_dir.path().to_owned();
        let mut session = test_session(old_dir);
        std::fs::write(&session.local_path, b"port = 8080\n").unwrap();
        let (old_hash, old_size, old_modified) = file_fingerprint(&session.local_path).unwrap();
        session.last_synced_hash = old_hash;
        session.last_prompted_hash = old_hash;
        session.last_observed_meta = Some((old_size, old_modified));

        let mut edits = ExternalEditManager::default();
        edits.sessions.insert(1, session);

        let probe = edits.session_probe("dev@host", "/srv/app.conf").unwrap();
        let state = inspect_local_copy(&probe.local_path, probe.last_synced_hash);
        assert_eq!(state, LocalCopyState::Clean);
        assert!(!should_reuse_before_download(probe.busy, &state));

        // Server updates the file with the same byte length as before.
        let new_dir = tempfile::tempdir().unwrap();
        let downloaded = test_downloaded(&new_dir, b"port = 9090\n", "/srv/app.conf", Some(0o644));
        let snapshot = edits.session_snapshot(probe.id).unwrap();
        assert_eq!(
            decide_reopen_after_download(&state, &snapshot, &downloaded),
            ReopenDecision::ReplaceWithDownloaded
        );

        let stale_dirs = edits.take_replaced_directories("dev@host", "/srv/app.conf", Some(1));
        assert!(edits.sessions.is_empty());
        assert_eq!(stale_dirs.len(), 1);
        drop(probe);
        drop(stale_dirs);
        assert!(!old_dir_path.exists());
    }

    #[test]
    fn reopening_clean_copy_reuses_watched_copy_only_when_remote_matches() {
        let old_dir = Arc::new(tempfile::tempdir().unwrap());
        let mut session = test_session(old_dir);
        std::fs::write(&session.local_path, b"port = 8080\n").unwrap();
        let (hash, size, modified) = file_fingerprint(&session.local_path).unwrap();
        session.last_synced_hash = hash;
        session.last_prompted_hash = hash;
        session.last_observed_meta = Some((size, modified));

        let mut edits = ExternalEditManager::default();
        edits.sessions.insert(1, session);
        let snapshot = edits.session_snapshot(1).unwrap();

        let same_dir = tempfile::tempdir().unwrap();
        let same_remote =
            test_downloaded(&same_dir, b"port = 8080\n", "/srv/app.conf", Some(0o644));
        assert_eq!(
            decide_reopen_after_download(&LocalCopyState::Clean, &snapshot, &same_remote),
            ReopenDecision::ReuseWatched
        );

        let retargeted =
            test_downloaded(&same_dir, b"port = 8080\n", "/srv/app-v2.conf", Some(0o644));
        assert_eq!(
            decide_reopen_after_download(&LocalCopyState::Clean, &snapshot, &retargeted),
            ReopenDecision::ReplaceWithDownloaded
        );

        let chmodded = test_downloaded(&same_dir, b"port = 8080\n", "/srv/app.conf", Some(0o600));
        assert_eq!(
            decide_reopen_after_download(&LocalCopyState::Clean, &snapshot, &chmodded),
            ReopenDecision::ReplaceWithDownloaded
        );
    }

    #[test]
    fn reopening_preserves_local_edits_made_during_download_or_while_busy() {
        let old_dir = Arc::new(tempfile::tempdir().unwrap());
        let mut session = test_session(old_dir);
        std::fs::write(&session.local_path, b"port = 8080\n").unwrap();
        let (hash, _, _) = file_fingerprint(&session.local_path).unwrap();
        session.last_synced_hash = hash;

        let new_dir = tempfile::tempdir().unwrap();
        let downloaded = test_downloaded(&new_dir, b"port = 9090\n", "/srv/app.conf", Some(0o644));

        // Local file edited while remote download was in flight.
        std::fs::write(&session.local_path, b"local unsaved-to-server change\n").unwrap();
        let edited_state = inspect_local_copy(&session.local_path, session.last_synced_hash);
        assert_eq!(edited_state, LocalCopyState::PreserveLocal);
        let idle_snapshot = SessionSyncSnapshot {
            last_synced_hash: session.last_synced_hash,
            canonical_remote_path: session.canonical_remote_path.clone(),
            permissions: session.permissions,
            busy: false,
        };
        assert_eq!(
            decide_reopen_after_download(&edited_state, &idle_snapshot, &downloaded),
            ReopenDecision::ReuseWatched
        );

        // Session became busy (prompt open or uploading) with a clean file on disk.
        let busy_snapshot = SessionSyncSnapshot { busy: true, ..idle_snapshot };
        assert!(should_reuse_before_download(true, &LocalCopyState::Clean));
        assert_eq!(
            decide_reopen_after_download(&LocalCopyState::Clean, &busy_snapshot, &downloaded),
            ReopenDecision::ReuseWatched
        );
    }

    #[test]
    fn reopening_missing_local_copy_forces_redownload() {
        let old_dir = Arc::new(tempfile::tempdir().unwrap());
        let session = test_session(old_dir);
        let state = inspect_local_copy(&session.local_path, session.last_synced_hash);
        assert_eq!(state, LocalCopyState::Missing);
        assert!(!should_reuse_before_download(false, &state));
        assert!(!should_reuse_before_download(true, &state));

        let new_dir = tempfile::tempdir().unwrap();
        let downloaded = test_downloaded(&new_dir, b"fresh copy\n", "/srv/app.conf", Some(0o644));
        let snapshot = SessionSyncSnapshot {
            last_synced_hash: downloaded.sha256,
            canonical_remote_path: downloaded.canonical_remote_path.clone(),
            permissions: downloaded.permissions,
            busy: true,
        };
        assert_eq!(
            decide_reopen_after_download(&state, &snapshot, &downloaded),
            ReopenDecision::ReplaceWithDownloaded
        );
    }

    #[test]
    fn change_state_machine_deduplicates_prompts_and_honors_auto_upload() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dir = temp_dir.path().to_owned();
        let mut session = test_session(Arc::new(temp_dir));

        // Same content as last synced: never prompt.
        assert_eq!(session.decide_change([1u8; 32], 10, None), ChangeAction::None);

        // First real edit: prompt once and mark prompt open.
        assert_eq!(session.decide_change([2u8; 32], 12, None), ChangeAction::Prompt);
        assert!(session.prompt_open);
        assert_eq!(session.decide_change([3u8; 32], 14, None), ChangeAction::None);

        // User ignores hash [2]: same hash must not re-prompt, but a newer edit [3] will.
        session.prompt_open = false;
        assert_eq!(session.decide_change([2u8; 32], 12, None), ChangeAction::None);
        assert_eq!(session.decide_change([3u8; 32], 14, None), ChangeAction::Prompt);

        // Once auto_upload is enabled, subsequent distinct edits upload without prompting.
        session.prompt_open = false;
        session.auto_upload = true;
        assert_eq!(session.decide_change([4u8; 32], 16, None), ChangeAction::AutoUpload);

        // Dropping the session cleans up its managed temporary directory.
        drop(session);
        assert!(!dir.exists());
    }
}
