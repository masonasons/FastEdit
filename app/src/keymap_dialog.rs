//! Options > Keyboard Shortcuts: change any command's shortcuts, or load
//! the GoldWave or Sound Forge layout. Every control is labelled. Commands
//! are in a tree: a branch per category (File, Edit, Playback...),
//! collapsed at first, each command reading "Command: keys"; both levels
//! sorted alphabetically.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use wxdragon::prelude::*;

use crate::keymap::{self, Combo, Command, Keymap};
use crate::state::with;

fn item_text(c: &Command, map: &Keymap) -> String {
    let keys = map.keys_text(&c.id);
    let keys = if keys.is_empty() { "no shortcut".to_string() } else { keys };
    format!("{}: {keys}", c.name)
}

/// Commands grouped by category for the tree: categories, and the commands
/// in each (index into `cmds`), both sorted by name.
fn groups(cmds: &[Command], keep: &[usize]) -> Vec<(&'static str, Vec<usize>)> {
    let mut out: Vec<(&'static str, Vec<usize>)> = Vec::new();
    for &i in keep {
        let c = &cmds[i];
        match out.iter_mut().find(|(cat, _)| *cat == c.category) {
            Some((_, v)) => v.push(i),
            None => out.push((c.category, vec![i])),
        }
    }
    out.sort_by_key(|(cat, _)| cat.to_lowercase());
    for (_, v) in out.iter_mut() {
        v.sort_by_key(|&i| cmds[i].name.to_lowercase());
    }
    out
}

/// Whether command `c` matches a search: every word of `query` is in its
/// name, its category or its shortcuts ("ctrl+shift"), or `query` is a
/// whole shortcut ("Ctrl+S") the command has. An empty search matches all.
fn matches(c: &Command, map: &Keymap, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    let words = format!("{} {}", c.name, c.category).to_lowercase();
    // A whole shortcut ("Ctrl+S", "F2", "Home"): the commands it runs, not
    // every one whose keys merely start the same way (Ctrl+Shift+...).
    if q.chars().count() > 1
        && let Some(combo) = Combo::parse(&q)
    {
        return map.keys(&c.id).contains(&combo) || words.contains(&q);
    }
    let hay = format!("{words} {}", map.keys_text(&c.id).to_lowercase());
    q.split_whitespace().all(|w| hay.contains(w))
}

/// The commands tree. Windows: the native tree view (wxTreeCtrl). Elsewhere
/// wxTreeCtrl is drawn by wxWidgets itself and screen readers (Orca,
/// VoiceOver) can't read it, so it's a wxDataViewTreeCtrl, which is GTK's
/// own tree view on Linux and an NSOutlineView on macOS. It's refilled
/// with the matches when searching.
#[derive(Clone)]
struct CommandTree {
    #[cfg(windows)]
    tree: TreeCtrl,
    #[cfg(windows)]
    root: Rc<TreeItemId>,
    #[cfg(not(windows))]
    tree: DataViewTreeCtrl,
    /// Each command's item (index into `cmds`); None when not shown.
    #[cfg(windows)]
    items: Rc<RefCell<Vec<Option<TreeItemId>>>>,
    #[cfg(not(windows))]
    items: Rc<RefCell<Vec<Option<DataViewItem>>>>,
    /// Native item ids back to command indexes.
    #[cfg(not(windows))]
    ids: Rc<RefCell<Vec<(usize, usize)>>>,
}

impl CommandTree {
    #[cfg(windows)]
    fn new(dlg: &Dialog) -> Self {
        let tree = TreeCtrl::builder(dlg)
            .with_size(Size::new(520, 300))
            .with_style(TreeCtrlStyle::HasButtons | TreeCtrlStyle::LinesAtRoot | TreeCtrlStyle::HideRoot)
            .build();
        tree.set_accessibility_label("Commands");
        let root = tree.add_root("Commands", None, None).expect("tree root");
        CommandTree { tree, root: Rc::new(root), items: Rc::new(RefCell::new(Vec::new())) }
    }

    #[cfg(not(windows))]
    fn new(dlg: &Dialog) -> Self {
        let tree = DataViewTreeCtrl::builder(dlg).with_size(Size::new(520, 300)).build();
        tree.set_accessibility_label("Commands");
        CommandTree { tree, items: Rc::new(RefCell::new(Vec::new())), ids: Rc::new(RefCell::new(Vec::new())) }
    }

    /// Fill the tree: a branch per category in `groups`, its commands
    /// under it; branches open when `expand` (search results).
    #[cfg(windows)]
    fn fill(&self, groups: &[(&'static str, Vec<usize>)], texts: &[String], expand: bool) {
        self.tree.delete_children(&self.root);
        let mut items: Vec<Option<TreeItemId>> = (0..texts.len()).map(|_| None).collect();
        for (cat, cmds) in groups {
            let Some(branch) = self.tree.append_item(&self.root, cat, None, None) else { continue };
            for &i in cmds {
                // Each command's item carries its index, which is how it's
                // found again.
                items[i] = self.tree.append_item_with_data(&branch, &texts[i], i, None, None);
            }
            if expand {
                self.tree.expand(&branch);
            }
        }
        *self.items.borrow_mut() = items;
    }

    #[cfg(not(windows))]
    fn fill(&self, groups: &[(&'static str, Vec<usize>)], texts: &[String], expand: bool) {
        self.tree.delete_all_items();
        let top = DataViewItem::default();
        let mut items: Vec<Option<DataViewItem>> = (0..texts.len()).map(|_| None).collect();
        let mut ids = Vec::new();
        for (cat, cmds) in groups {
            let branch = self.tree.append_container(&top, cat, -1, -1);
            for &i in cmds {
                let item = self.tree.append_item(&branch, &texts[i], -1);
                if let Some(id) = item.get_id::<std::ffi::c_void>() {
                    ids.push((id as usize, i));
                }
                items[i] = Some(item);
            }
            if expand {
                self.tree.expand(&branch);
            }
        }
        *self.items.borrow_mut() = items;
        *self.ids.borrow_mut() = ids;
    }

    fn add_to(&self, sizer: &BoxSizer) {
        sizer.add(&self.tree, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 8);
    }

    fn focus(&self) {
        self.tree.set_focus();
    }

    /// The selected command (None for a category).
    fn selected(&self) -> Option<usize> {
        #[cfg(windows)]
        {
            let item = self.tree.get_selection()?;
            let data = self.tree.get_custom_data_direct(&item)?;
            data.downcast_ref::<usize>().copied()
        }
        #[cfg(not(windows))]
        {
            let id = self.tree.get_selection()?.get_id::<std::ffi::c_void>()? as usize;
            self.ids.borrow().iter().find(|(x, _)| *x == id).map(|(_, i)| *i)
        }
    }

    fn set_text(&self, i: usize, text: &str) {
        if let Some(Some(item)) = self.items.borrow().get(i) {
            self.tree.set_item_text(item, text);
        }
    }

    /// Select command `i` if it's shown.
    fn select_command(&self, i: usize) {
        if let Some(Some(item)) = self.items.borrow().get(i) {
            #[cfg(windows)]
            self.tree.select_item(item);
            #[cfg(not(windows))]
            self.tree.select(item);
        }
    }

    /// Select the first category.
    fn select_first(&self) {
        #[cfg(windows)]
        if let Some((first, _)) = self.tree.get_first_child(&self.root) {
            self.tree.select_item(&first);
        }
        #[cfg(not(windows))]
        {
            let top = DataViewItem::default();
            if self.tree.get_child_count(&top) > 0 {
                self.tree.select(&self.tree.get_nth_child(&top, 0));
            }
        }
    }

    fn on_selection_changed(&self, f: impl Fn() + 'static) {
        self.tree.on_selection_changed(move |_| f());
    }
}
fn labelled(parent: &Dialog, sizer: &BoxSizer, text: &str) {
    let l = StaticText::builder(parent).with_label(&format!("{text}:")).build();
    sizer.add(&l, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 8);
}

/// Ask for a key press. `None` if cancelled with Escape.
fn capture(parent: &Dialog, prompt: &str) -> Option<Combo> {
    let prompt = prompt.to_string();
    let dlg = Dialog::builder(parent, "Press a Shortcut").with_style(DialogStyle::DefaultDialogStyle).build();
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    let text = StaticText::builder(&dlg).with_label(&prompt).build();
    sizer.add(&text, 0, SizerFlag::All, 12);
    // A focusable panel named with the prompt, so the screen reader reads it.
    let pad = Panel::builder(&dlg).with_size(Size::new(320, 20)).build();
    pad.set_can_focus(true);
    pad.set_accessibility_label(&prompt);
    sizer.add(&pad, 0, SizerFlag::Expand | SizerFlag::All, 8);
    dlg.set_sizer_and_fit(sizer, true);
    dlg.centre();

    let got: Rc<Cell<Option<Combo>>> = Rc::new(Cell::new(None));
    {
        let got = got.clone();
        dlg.on_char_hook(move |e: WindowEventData| {
            if let WindowEventData::Keyboard(k) = &e {
                if let Some(c) = Combo::from_event(k) {
                    if c == Combo::new(false, false, false, WXK_ESCAPE) {
                        dlg.end_modal(ID_CANCEL);
                    } else {
                        got.set(Some(c));
                        dlg.end_modal(ID_OK);
                    }
                    return; // consumed
                }
            }
            e.skip(true);
        });
    }
    pad.set_focus();
    let ok = dlg.show_modal() == ID_OK;
    dlg.destroy();
    if ok { got.get() } else { None }
}

pub fn show() {
    let Some((frame, current)) = with(|s| (s.frame, s.keymap.clone())) else { return };
    let cmds: Rc<Vec<Command>> = Rc::new(keymap::commands());
    let map = Rc::new(RefCell::new(current));

    let dlg = Dialog::builder(&frame, "Keyboard Shortcuts")
        .with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder)
        .build();
    let root = BoxSizer::builder(Orientation::Vertical).build();

    // Search: by name, or by shortcut (typed, or pressed with the button).
    labelled(&dlg, &root, "Search commands by name or shortcut");
    let srow = BoxSizer::builder(Orientation::Horizontal).build();
    let search = TextCtrl::builder(&dlg).build();
    search.set_accessibility_label("Search commands by name or shortcut");
    let find_key = Button::builder(&dlg).with_label("Find by &Pressing a Key...").build();
    srow.add(&search, 1, SizerFlag::All, 4);
    srow.add(&find_key, 0, SizerFlag::All, 4);
    root.add_sizer(&srow, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 4);

    labelled(&dlg, &root, "Commands");
    let texts: Vec<String> = cmds.iter().map(|c| item_text(c, &map.borrow())).collect();
    let list = CommandTree::new(&dlg);
    list.fill(&groups(&cmds, &(0..cmds.len()).collect::<Vec<_>>()), &texts, false);
    // The text currently shown for each command, in `cmds` order.
    let shown: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(texts));
    let selected_cmd = {
        let (cmds, list) = (cmds.clone(), list.clone());
        move || -> Option<Command> { cmds.get(list.selected()?).cloned() }
    };
    list.add_to(&root);

    labelled(&dlg, &root, "Shortcuts for this command");
    let keys = ListBox::builder(&dlg).with_size(Size::new(520, 70)).build();
    keys.set_accessibility_label("Shortcuts for this command");
    root.add(&keys, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 8);

    let row = BoxSizer::builder(Orientation::Horizontal).build();
    let add = Button::builder(&dlg).with_label("&Add Shortcut...").build();
    let remove = Button::builder(&dlg).with_label("&Remove Shortcut").build();
    row.add(&add, 0, SizerFlag::All, 4);
    row.add(&remove, 0, SizerFlag::All, 4);
    root.add_sizer(&row, 0, SizerFlag::Left | SizerFlag::Right, 4);

    let prow = BoxSizer::builder(Orientation::Horizontal).build();
    let plabel = StaticText::builder(&dlg).with_label("Preset:").build();
    let preset_names: Vec<String> = keymap::PRESETS.iter().map(|p| p.1.to_string()).collect();
    let preset = Choice::builder(&dlg).with_choices(preset_names).build();
    preset.set_accessibility_label("Preset");
    let cur_preset = keymap::PRESETS.iter().position(|p| p.0 == map.borrow().preset).unwrap_or(0);
    preset.set_selection(cur_preset as u32);
    let load = Button::builder(&dlg).with_label("&Load Preset").build();
    prow.add(&plabel, 0, SizerFlag::AlignCenterVertical | SizerFlag::All, 4);
    prow.add(&preset, 1, SizerFlag::All, 4);
    prow.add(&load, 0, SizerFlag::All, 4);
    root.add_sizer(&prow, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 4);

    let brow = BoxSizer::builder(Orientation::Horizontal).build();
    brow.add_stretch_spacer(1);
    let ok = Button::builder(&dlg).with_id(ID_OK).with_label("OK").build();
    let cancel = Button::builder(&dlg).with_id(ID_CANCEL).with_label("Cancel").build();
    brow.add(&ok, 0, SizerFlag::All, 4);
    brow.add(&cancel, 0, SizerFlag::All, 4);
    root.add_sizer(&brow, 0, SizerFlag::Expand | SizerFlag::All, 4);
    dlg.set_sizer_and_fit(root, true);
    dlg.centre();

    // Refill the command texts and the selected command's shortcut list.
    let refresh = {
        let (cmds, map, shown, selected_cmd, list) =
            (cmds.clone(), map.clone(), shown.clone(), selected_cmd.clone(), list.clone());
        move || {
            let m = map.borrow();
            for (i, c) in cmds.iter().enumerate() {
                let t = item_text(c, &m);
                if shown.borrow()[i] == t {
                    continue;
                }
                // The name leads the text, so the item keeps its place.
                list.set_text(i, &t);
                shown.borrow_mut()[i] = t;
            }
            keys.clear();
            if let Some(c) = selected_cmd() {
                for k in m.keys(&c.id) {
                    keys.append(&k.display());
                }
                if keys.get_count() > 0 {
                    keys.set_selection(0, true);
                }
            }
        }
    };
    {
        let r = refresh.clone();
        list.on_selection_changed(move || r());
    }
    // Refill the tree with what matches the search (all of it, collapsed,
    // when the search is empty; otherwise the matches, opened, the first
    // one selected). Returns how many commands match.
    let apply_search = {
        let (cmds, map, shown, list, r) = (cmds.clone(), map.clone(), shown.clone(), list.clone(), refresh.clone());
        move || -> usize {
            let q = search.get_value();
            let (texts, keep) = {
                let m = map.borrow();
                let texts: Vec<String> = cmds.iter().map(|c| item_text(c, &m)).collect();
                let keep: Vec<usize> = (0..cmds.len()).filter(|&i| matches(&cmds[i], &m, &q)).collect();
                (texts, keep)
            };
            let g = groups(&cmds, &keep);
            let searching = !q.trim().is_empty();
            list.fill(&g, &texts, searching);
            *shown.borrow_mut() = texts;
            match g.first().and_then(|(_, v)| v.first()) {
                Some(&first) if searching => list.select_command(first),
                _ => list.select_first(),
            }
            r();
            keep.len()
        }
    };
    {
        let apply = apply_search.clone();
        search.on_text_changed(move |_| {
            apply();
        });
    }
    {
        let (cmds, map, apply, list) = (cmds.clone(), map.clone(), apply_search.clone(), list.clone());
        find_key.on_click(move |_| {
            let Some(combo) = capture(&dlg, "Press the shortcut to look for. Escape cancels.") else { return };
            search.set_value(&combo.display());
            apply();
            let users: Vec<String> =
                cmds.iter().filter(|c| map.borrow().keys(&c.id).contains(&combo)).map(|c| c.name.clone()).collect();
            let msg = match users.as_slice() {
                [] => format!("{} isn't used", combo.spoken()),
                [one] => format!("{} is {one}", combo.spoken()),
                many => format!("{} is used by {} commands: {}", combo.spoken(), many.len(), many.join(", ")),
            };
            with(|s| s.say(&msg));
            list.focus();
        });
    }
    {
        let (cmds, map, r, selected_cmd, list) =
            (cmds.clone(), map.clone(), refresh.clone(), selected_cmd.clone(), list.clone());
        add.on_click(move |_| {
            let Some(c) = selected_cmd() else {
                with(|s| s.say("Choose a command first (not a category)"));
                return;
            };
            let Some(combo) = capture(&dlg, &format!("Press the new shortcut for {}. Escape cancels.", c.name)) else { return };
            let owner = map.borrow().command_for(combo).map(str::to_string);
            if let Some(owner) = owner.filter(|o| *o != c.id) {
                let owner_name = cmds.iter().find(|x| x.id == owner).map_or(owner.clone(), |x| x.name.clone());
                let msg = format!("{} is used by {owner_name}. Use it for {} instead?", combo.display(), c.name);
                let answer = MessageDialog::builder(&dlg, &msg, "Keyboard Shortcuts")
                    .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
                    .build()
                    .show_modal();
                if answer != ID_YES {
                    return;
                }
            }
            map.borrow_mut().add(&c.id, combo);
            r();
            with(|s| s.say(&format!("{} added for {}", combo.spoken(), c.name)));
            list.focus();
        });
    }
    {
        let (map, r, selected_cmd) = (map.clone(), refresh.clone(), selected_cmd.clone());
        remove.on_click(move |_| {
            let Some(c) = selected_cmd() else { return };
            let ks = map.borrow().keys(&c.id).to_vec();
            let Some(k) = keys.get_selection().and_then(|i| ks.get(i as usize).copied()).or(ks.first().copied()) else {
                with(|s| s.say(&format!("{} has no shortcut", c.name)));
                return;
            };
            map.borrow_mut().remove(&c.id, k);
            r();
            with(|s| s.say(&format!("{} removed", k.spoken())));
        });
    }
    {
        let (map, r) = (map.clone(), refresh.clone());
        load.on_click(move |_| {
            let Some((key, name)) = preset.get_selection().and_then(|i| keymap::PRESETS.get(i as usize)) else { return };
            let msg = format!("Replace all shortcuts with the {name} layout?");
            let answer = MessageDialog::builder(&dlg, &msg, "Keyboard Shortcuts")
                .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::IconQuestion)
                .build()
                .show_modal();
            if answer != ID_YES {
                return;
            }
            *map.borrow_mut() = Keymap::preset(key);
            r();
            with(|s| s.say(&format!("{name} layout loaded")));
        });
    }

    // Categories start collapsed; start on the first one.
    list.select_first();
    refresh();
    list.focus();
    let accepted = dlg.show_modal() == ID_OK;
    dlg.destroy();
    if !accepted {
        return;
    }
    let new = map.borrow().clone();
    with(|s| {
        if let Err(e) = new.save() {
            s.say(&format!("Could not save shortcuts: {e}"));
        }
        s.settings.space_stops = new.space_stops();
        let _ = s.settings.save();
        s.keymap = new;
        s.relabel_menus();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_by_name_and_by_shortcut() {
        let cmds = keymap::commands();
        let map = Keymap::preset("goldwave");
        let found = |q: &str| -> Vec<String> { cmds.iter().filter(|c| matches(c, &map, q)).map(|c| c.id.clone()).collect() };
        // Every word must be there, in any order.
        assert_eq!(found("speak position"), ["speak_position"]);
        assert_eq!(found("POSITION speak"), ["speak_position"]);
        // A whole shortcut finds what it runs, not Ctrl+Shift+S and friends.
        assert_eq!(found("Ctrl+S"), ["save"]);
        assert_eq!(found("ctrl+s"), ["save"]);
        // Part of a shortcut searches the shortcut text.
        assert!(found("ctrl+shift").len() > 1);
        // Empty: everything.
        assert_eq!(found("  ").len(), cmds.len());
        assert!(found("zoom step").iter().any(|id| id == "zoom_set_100ms"));
        assert!(found("no such command at all").is_empty());
    }
}