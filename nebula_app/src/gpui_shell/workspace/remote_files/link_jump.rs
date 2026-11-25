//! Terminal Ctrl+click remote path jump into the SFTP browser.
//!
//! Resolves `~` against the remote host's home directory (never local Windows
//! `C:\Users\...`), and resolves file paths to their containing directory.

use gpui::{Context, Entity, Window};

use crate::display::side_panel::PanelView;
use crate::gpui_shell::terminal::view::TerminalView;
use crate::i18n::Message;

use super::{NebulaWorkspace, remote_call, remote_home};

#[derive(Debug, PartialEq, Eq)]
enum RemoteLinkPath {
    Home(String),
    Absolute(String),
    Relative(String),
}

fn parse_remote_link_path(raw: &str) -> Option<RemoteLinkPath> {
    let trimmed = raw.trim().trim_matches(|c| matches!(c, '"' | '\'')).trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if trimmed == "~" {
        return Some(RemoteLinkPath::Home(String::new()));
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix(r"~\")) {
        let normalized = rest.replace('\\', "/");
        return Some(RemoteLinkPath::Home(normalized.trim_start_matches('/').to_owned()));
    }
    if trimmed.starts_with('/') {
        return Some(RemoteLinkPath::Absolute(crate::ssh_sftp::normalize_remote_path("/", trimmed)));
    }
    Some(RemoteLinkPath::Relative(trimmed.replace('\\', "/")))
}

fn resolve_remote_link_path(
    parsed: &RemoteLinkPath,
    remote_home_dir: Option<&str>,
    remote_cwd: Option<&str>,
) -> Option<String> {
    match parsed {
        RemoteLinkPath::Home(rest) => {
            let home = remote_home_dir?;
            Some(if rest.is_empty() {
                crate::ssh_sftp::normalize_remote_path("/", home)
            } else {
                crate::ssh_sftp::normalize_remote_path(home, rest)
            })
        },
        RemoteLinkPath::Absolute(path) => Some(path.clone()),
        RemoteLinkPath::Relative(rel) => {
            let base = remote_cwd.filter(|cwd| !cwd.is_empty()).or(remote_home_dir)?;
            Some(crate::ssh_sftp::normalize_remote_path(base, rel))
        },
    }
}

impl NebulaWorkspace {
    pub(in crate::gpui_shell::workspace) fn jump_remote_path_from_terminal(
        &mut self,
        view: &Entity<TerminalView>,
        raw_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(parsed) = parse_remote_link_path(&raw_path) else {
            return;
        };
        let (pane, destination, pane_cwd) = {
            let view = view.read(cx);
            let Some(destination) = view.ready_ssh_destination().map(str::to_owned) else {
                return;
            };
            (view.pane_id, destination, view.remote_cwd())
        };
        if self.focused_remote_pane(cx).is_none_or(|(focused, _, _)| focused != pane) {
            return;
        }

        // Open or switch the side panel to SFTP Files so the jumped directory is visible.
        self.details_panel.section = None;
        if !self.side_panel.open {
            self.toggle_side_panel(PanelView::Files, cx);
        } else if self.side_panel.view != PanelView::Files {
            self.select_side_panel_view(PanelView::Files, cx);
        }
        self.sync_remote_browser_to_active(cx);

        let Some(session) = self.remote_browser.browse_sessions.get(&pane).cloned() else {
            return;
        };
        let fallback_cwd = pane_cwd
            .filter(|cwd| !cwd.is_empty())
            .or_else(|| (!self.remote_browser.path.is_empty()).then(|| self.remote_browser.path.clone()));
        let generation = self.bump_remote_generation();
        self.remote_browser.last_outcome = None;
        self.remote_browser.following_cwd = false;
        self.remote_browser.loading = true;
        self.remote_browser.pending_path = None;
        self.remote_path = None;
        cx.notify();

        let destination_for_call = destination.clone();
        self.remote_browser.navigation = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = remote_call(move || async move {
                let needs_home = matches!(parsed, RemoteLinkPath::Home(_))
                    || (matches!(parsed, RemoteLinkPath::Relative(_)) && fallback_cwd.is_none());
                let resolved_home = if needs_home {
                    session
                        .canonicalize_home()
                        .await
                        .ok()
                        .or_else(|| remote_home(&destination_for_call))
                } else {
                    None
                };
                let Some(target) = resolve_remote_link_path(
                    &parsed,
                    resolved_home.as_deref(),
                    fallback_cwd.as_deref(),
                ) else {
                    return Err("无法解析远端路径".to_owned());
                };
                let (dir, selected_file) = session.resolve_jump_directory(&target).await?;
                let entries = session.list_dir(&dir).await?;
                Ok((dir, entries, selected_file))
            })
            .await;

            let _ = this.update_in(cx, |workspace, window, cx| {
                if workspace.remote_browser.generation != generation
                    || workspace.remote_browser.pane != Some(pane)
                    || workspace.remote_browser.destination != destination
                {
                    return;
                }
                workspace.remote_browser.loading = false;
                workspace.remote_browser.pending_path = None;
                workspace.remote_browser.following_cwd = false;
                match outcome {
                    Some(Ok((dir, entries, selected_file))) => {
                        workspace.remote_browser.set_entries(entries);
                        workspace.remote_browser.path = dir;
                        workspace.remote_browser.error = None;
                        workspace.remote_browser.retry_path = None;
                        if let Some(file_path) = selected_file
                            && let Some(index) = workspace
                                .remote_browser
                                .entries
                                .iter()
                                .position(|entry| entry.path == file_path)
                        {
                            workspace.remote_browser.selection.select_only(&file_path);
                            workspace
                                .remote_files_scroll
                                .scroll_to_item(index, gpui::ScrollStrategy::Center);
                        } else {
                            workspace.remote_browser.selection.clear();
                            workspace
                                .remote_files_scroll
                                .scroll_to_item(0, gpui::ScrollStrategy::Top);
                        }
                    },
                    Some(Err(message)) => {
                        workspace.remote_browser.error = Some(message.clone());
                        crate::gpui_shell::toast::toast(
                            window,
                            cx,
                            crate::display::ToastKind::Warning,
                            message,
                        );
                    },
                    None => {
                        let message = crate::gpui_shell::config::ui_language(cx)
                            .text(Message::FilesRemoteConnectionUnavailable)
                            .to_owned();
                        workspace.remote_browser.error = Some(message.clone());
                        crate::gpui_shell::toast::toast(
                            window,
                            cx,
                            crate::display::ToastKind::Warning,
                            message,
                        );
                    },
                }
                cx.notify();
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_links_parse_as_remote_home_never_local_windows_profile() {
        assert_eq!(parse_remote_link_path("~"), Some(RemoteLinkPath::Home(String::new())));
        assert_eq!(
            parse_remote_link_path("~/projects/app.rs"),
            Some(RemoteLinkPath::Home("projects/app.rs".into()))
        );
        assert_eq!(
            parse_remote_link_path(r"~\docs\readme.md"),
            Some(RemoteLinkPath::Home("docs/readme.md".into()))
        );
        assert_eq!(
            resolve_remote_link_path(
                &parse_remote_link_path("~").unwrap(),
                Some("/home/alice"),
                Some("/var/log"),
            ),
            Some("/home/alice".into())
        );
        assert_eq!(
            resolve_remote_link_path(
                &parse_remote_link_path("~/app/main.rs").unwrap(),
                Some("/root"),
                None,
            ),
            Some("/root/app/main.rs".into())
        );
    }

    #[test]
    fn absolute_and_relative_remote_links_resolve_on_posix_paths() {
        assert_eq!(
            resolve_remote_link_path(
                &parse_remote_link_path("/var/log/nginx/error.log").unwrap(),
                Some("/home/alice"),
                Some("/tmp"),
            ),
            Some("/var/log/nginx/error.log".into())
        );
        assert_eq!(
            resolve_remote_link_path(
                &parse_remote_link_path("./src/lib.rs").unwrap(),
                Some("/home/alice"),
                Some("/srv/app"),
            ),
            Some("/srv/app/src/lib.rs".into())
        );
        assert_eq!(
            resolve_remote_link_path(
                &parse_remote_link_path("../shared/config.toml").unwrap(),
                Some("/home/alice"),
                Some("/srv/app"),
            ),
            Some("/srv/shared/config.toml".into())
        );
    }
}
