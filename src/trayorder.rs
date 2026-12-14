//! The order of the tray icons, in the dock and in the overflow pop-up, as arranged by
//! dragging them. One list covers both, so an icon moved between the two keeps its place
//! among the others. It's kept in `tray-order.txt`, one icon per line (its app's path and
//! icon id, or its GUID), so it outlasts restarts and apps that start in another order, and
//! icons of apps that aren't running keep their place. Icons it doesn't list yet come after
//! the listed ones, in the order their apps added them.

use crate::tray::{IconKey, TrayIcon};

pub struct TrayOrder {
    ids: Vec<String>,
}

impl TrayOrder {
    pub fn load() -> Self {
        let ids = std::fs::read_to_string(path())
            .map(|s| s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !l.starts_with('#')).collect())
            .unwrap_or_default();
        TrayOrder { ids }
    }

    pub fn save(&self) {
        let mut s = String::from("# win-dock tray icon order: an app's path and icon id, or an icon's GUID\n");
        // Icons known only by their window (no path) can't be found again after a restart.
        for id in self.ids.iter().filter(|id| !id.starts_with("window:")) {
            s.push_str(id);
            s.push('\n');
        }
        let _ = std::fs::write(path(), s);
    }

    /// Sorts icons into the arranged order (a stable sort: unlisted ones keep theirs).
    pub fn sort(&self, icons: &mut [TrayIcon]) {
        icons.sort_by_cached_key(|i| self.ids.iter().position(|x| *x == id(i)).unwrap_or(usize::MAX));
    }

    /// A group of icons (the dock's, or the overflow's) now reads `group`, in that order:
    /// they take the group's places in the list, the others keep theirs.
    pub fn arrange(&mut self, group: &[IconKey]) {
        let icons = crate::tray::icons();
        let ids: Vec<String> = group.iter().filter_map(|k| icons.iter().find(|i| i.key == *k)).map(id).collect();
        arrange(&mut self.ids, &ids);
    }
}

fn path() -> std::path::PathBuf {
    crate::util::state_dir().join("tray-order.txt")
}

/// What an icon is known by across restarts: its GUID, or its app and the app's id for it.
fn id(icon: &TrayIcon) -> String {
    match (icon.key, &icon.exe) {
        (IconKey::Guid(g), _) => format!("guid:{g:032x}"),
        (IconKey::Id(_, uid), Some(exe)) => format!("{}|{uid}", exe.to_lowercase()),
        (IconKey::Id(hwnd, uid), None) => format!("window:{hwnd:x}|{uid}"),
    }
}

/// `group`'s items take the places in `ids` that they hold between them, in `group`'s
/// order; items new to the list go at its end first.
fn arrange(ids: &mut Vec<String>, group: &[String]) {
    for g in group {
        if !ids.contains(g) {
            ids.push(g.clone());
        }
    }
    let mut slots: Vec<usize> = group.iter().filter_map(|g| ids.iter().position(|x| x == g)).collect();
    slots.sort_unstable();
    slots.dedup();
    for (slot, g) in slots.into_iter().zip(group) {
        ids[slot] = g.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::arrange;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_group_reorders_in_its_own_places() {
        // a, b, c are in the dock; x, y in the overflow (or not running).
        let mut ids = v(&["a", "x", "b", "y", "c"]);
        arrange(&mut ids, &v(&["c", "a", "b"]));
        assert_eq!(ids, v(&["c", "x", "a", "y", "b"]));
    }

    #[test]
    fn an_icon_moved_into_a_group_lands_where_it_was_dropped() {
        // x, dropped from the overflow between b and c.
        let mut ids = v(&["a", "x", "b", "y", "c"]);
        arrange(&mut ids, &v(&["a", "b", "x", "c"]));
        assert_eq!(ids, v(&["a", "b", "x", "y", "c"]));
    }

    #[test]
    fn new_icons_join_the_list() {
        let mut ids = v(&["a", "b"]);
        arrange(&mut ids, &v(&["n", "b", "a"]));
        assert_eq!(ids, v(&["n", "b", "a"]));
        let mut ids = Vec::new();
        arrange(&mut ids, &v(&["p", "q"]));
        assert_eq!(ids, v(&["p", "q"]));
    }
}
