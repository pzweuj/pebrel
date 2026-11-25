//! Column-header sorting for the SFTP remote file browser.

use std::cmp::Ordering;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};

use crate::gpui_shell::prelude::*;
use crate::i18n::Message;
use crate::ssh_sftp::{SftpEntry, SftpEntryKind};

use super::NebulaWorkspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteSortField {
    Name,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteSortDirection {
    Ascending,
    Descending,
}

impl RemoteSortDirection {
    fn flipped(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RemoteSort {
    pub(super) field: RemoteSortField,
    pub(super) direction: RemoteSortDirection,
}

impl Default for RemoteSort {
    fn default() -> Self {
        Self { field: RemoteSortField::Name, direction: RemoteSortDirection::Ascending }
    }
}

impl RemoteSort {
    pub(super) fn toggle(&mut self, field: RemoteSortField) {
        if self.field == field {
            self.direction = self.direction.flipped();
        } else {
            self.field = field;
            self.direction = RemoteSortDirection::Ascending;
        }
    }
}

fn compare_names(left: &SftpEntry, right: &SftpEntry) -> Ordering {
    left.name.to_lowercase().cmp(&right.name.to_lowercase()).then_with(|| left.name.cmp(&right.name))
}

/// Sort remote directory entries while keeping directories grouped ahead of files.
pub(super) fn sort_entries(entries: &mut [SftpEntry], sort: RemoteSort) {
    entries.sort_by(|left, right| {
        let left_is_dir = matches!(left.kind, SftpEntryKind::Directory);
        let right_is_dir = matches!(right.kind, SftpEntryKind::Directory);
        let group = (!left_is_dir).cmp(&(!right_is_dir));
        if group != Ordering::Equal {
            return group;
        }
        match sort.field {
            RemoteSortField::Name => {
                let order = compare_names(left, right);
                match sort.direction {
                    RemoteSortDirection::Ascending => order,
                    RemoteSortDirection::Descending => order.reverse(),
                }
            },
            RemoteSortField::Size => {
                if left_is_dir {
                    return compare_names(left, right);
                }
                let size_order = match sort.direction {
                    RemoteSortDirection::Ascending => left.size.cmp(&right.size),
                    RemoteSortDirection::Descending => right.size.cmp(&left.size),
                };
                size_order.then_with(|| compare_names(left, right))
            },
        }
    });
}

impl NebulaWorkspace {
    pub(super) fn toggle_remote_sort(
        &mut self,
        field: RemoteSortField,
        cx: &mut Context<'_, Self>,
    ) {
        self.remote_browser.sort.toggle(field);
        let sort = self.remote_browser.sort;
        sort_entries(&mut self.remote_browser.entries, sort);
        cx.notify();
    }

    pub(super) fn render_remote_column_header(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let hover_bg = theme.list_hover;
        let active_bg = theme.tab_active;
        let language = crate::gpui_shell::config::ui_language(cx);
        let sort = self.remote_browser.sort;

        let name_active = sort.field == RemoteSortField::Name;
        let size_active = sort.field == RemoteSortField::Size;
        let direction_icon = |direction: RemoteSortDirection| match direction {
            RemoteSortDirection::Ascending => IconName::ChevronUp,
            RemoteSortDirection::Descending => IconName::ChevronDown,
        };
        let name_tip = match (name_active, sort.direction) {
            (true, RemoteSortDirection::Ascending) => "A → Z",
            (true, RemoteSortDirection::Descending) => "Z → A",
            (false, _) => "A → Z",
        };
        let size_tip = match (size_active, sort.direction) {
            (true, RemoteSortDirection::Ascending) => "0 → ∞",
            (true, RemoteSortDirection::Descending) => "∞ → 0",
            (false, _) => "0 → ∞",
        };

        h_flex()
            .h(px(24.0))
            .px(px(12.0))
            .gap(px(4.0))
            .flex_shrink_0()
            .items_center()
            .text_xs()
            .child(
                div().flex_1().min_w_0().flex().items_center().child(
                    h_flex()
                        .id("remote-files-sort-name")
                        .debug_selector(|| "remote-files-sort-name".to_owned())
                        .h(px(22.0))
                        .px(px(4.0))
                        .gap(px(3.0))
                        .items_center()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .text_color(if name_active { foreground } else { muted })
                        .when(name_active, |el| el.font_weight(FontWeight::MEDIUM))
                        .hover(move |el| el.bg(hover_bg).text_color(foreground))
                        .active(move |el| el.bg(active_bg))
                        .tooltip(move |window, cx| Tooltip::new(name_tip).build(window, cx))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_remote_sort(RemoteSortField::Name, cx);
                        }))
                        .child(language.text(Message::CommonName))
                        .when(name_active, |el| {
                            el.child(Icon::new(direction_icon(sort.direction)).size(px(12.0)))
                        }),
                ),
            )
            .child(
                h_flex()
                    .id("remote-files-sort-size")
                    .debug_selector(|| "remote-files-sort-size".to_owned())
                    .h(px(22.0))
                    .px(px(4.0))
                    .gap(px(3.0))
                    .flex_shrink_0()
                    .items_center()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_color(if size_active { foreground } else { muted })
                    .when(size_active, |el| el.font_weight(FontWeight::MEDIUM))
                    .hover(move |el| el.bg(hover_bg).text_color(foreground))
                    .active(move |el| el.bg(active_bg))
                    .tooltip(move |window, cx| Tooltip::new(size_tip).build(window, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_remote_sort(RemoteSortField::Size, cx);
                    }))
                    .when(size_active, |el| {
                        el.child(Icon::new(direction_icon(sort.direction)).size(px(12.0)))
                    })
                    .child(language.text(Message::CommonSize)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, kind: SftpEntryKind, size: u64) -> SftpEntry {
        SftpEntry {
            name: name.to_owned(),
            path: format!("/{name}"),
            kind,
            size,
            modified: 0,
            permissions: String::new(),
            is_parent: false,
        }
    }

    #[test]
    fn name_sort_toggles_between_a_to_z_and_z_to_a_with_directories_first() {
        let mut entries = vec![
            item("zeta.txt", SftpEntryKind::File, 10),
            item("dir_b", SftpEntryKind::Directory, 0),
            item("Alpha.txt", SftpEntryKind::File, 50),
            item("dir_a", SftpEntryKind::Directory, 0),
        ];
        let mut sort = RemoteSort::default();
        sort_entries(&mut entries, sort);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["dir_a", "dir_b", "Alpha.txt", "zeta.txt"]
        );

        sort.toggle(RemoteSortField::Name);
        assert_eq!(sort.direction, RemoteSortDirection::Descending);
        sort_entries(&mut entries, sort);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["dir_b", "dir_a", "zeta.txt", "Alpha.txt"]
        );

        sort.toggle(RemoteSortField::Name);
        assert_eq!(sort.direction, RemoteSortDirection::Ascending);
        sort_entries(&mut entries, sort);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["dir_a", "dir_b", "Alpha.txt", "zeta.txt"]
        );
    }

    #[test]
    fn size_sort_toggles_ascending_and_descending_keeping_directories_first() {
        let mut entries = vec![
            item("medium.bin", SftpEntryKind::File, 200),
            item("folder", SftpEntryKind::Directory, 4096),
            item("small.bin", SftpEntryKind::File, 10),
            item("large.bin", SftpEntryKind::File, 5000),
        ];
        let mut sort = RemoteSort::default();
        sort.toggle(RemoteSortField::Size);
        assert_eq!(sort, RemoteSort { field: RemoteSortField::Size, direction: RemoteSortDirection::Ascending });
        sort_entries(&mut entries, sort);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["folder", "small.bin", "medium.bin", "large.bin"]
        );

        sort.toggle(RemoteSortField::Size);
        assert_eq!(sort.direction, RemoteSortDirection::Descending);
        sort_entries(&mut entries, sort);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["folder", "large.bin", "medium.bin", "small.bin"]
        );
    }
}
