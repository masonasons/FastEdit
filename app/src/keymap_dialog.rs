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

fn labelled(parent: &Dialog, sizer: &BoxSizer, text: &str) {
    let l = StaticText::builder(parent).with_label(&format!("{text}:")).build();
    sizer.add(&l, 0, SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 8);
}

/// Ask for a key press. `None` if cancelled with Escape.
fn capture(parent: &Dialog, name: &str) -> Option<Combo> {
    let prompt = format!("Press the new shortcut for {name}. Escape cancels.");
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

    labelled(&dlg, &root, "Commands");
    let texts: Vec<String> = cmds.iter().map(|c| item_text(c, &map.borrow())).collect();
    let list = TreeCtrl::builder(&dlg)
        .with_size(Size::new(520, 300))
        .with_style(TreeCtrlStyle::HasButtons | TreeCtrlStyle::LinesAtRoot | TreeCtrlStyle::HideRoot)
        .build();
    list.set_accessibility_label("Commands");
    // A branch per category, in order of first appearance; each command's
    // item carries its index into `cmds`, which is how it's found again.
    let tree_root = list.add_root("Commands", None, None).expect("tree root");
    let mut branches: Vec<(&str, TreeItemId)> = Vec::new();
    let mut items: Vec<Option<TreeItemId>> = Vec::with_capacity(cmds.len());
    for (i, c) in cmds.iter().enumerate() {
        let branch = match branches.iter().find(|(cat, _)| *cat == c.category) {
            Some((_, b)) => b.clone(),
            None => {
                let b = list.append_item(&tree_root, c.category, None, None).expect("category branch");
                branches.push((c.category, b.clone()));
                b
            }
        };
        items.push(list.append_item_with_data(&branch, &texts[i], i, None, None));
    }
    list.sort_children(&tree_root);
    for (_, b) in &branches {
        list.sort_children(b);
    }
    let items = Rc::new(items);
    // The text currently shown for each command, in `cmds` order.
    let shown: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(texts));
    let selected_cmd = {
        let cmds = cmds.clone();
        move || -> Option<Command> {
            let item = list.get_selection()?;
            let data = list.get_custom_data_direct(&item)?;
            let i = *data.downcast_ref::<usize>()?;
            cmds.get(i).cloned()
        }
    };
    root.add(&list, 1, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right, 8);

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
        let (cmds, map, shown, selected_cmd, items) =
            (cmds.clone(), map.clone(), shown.clone(), selected_cmd.clone(), items.clone());
        move || {
            let m = map.borrow();
            for (i, c) in cmds.iter().enumerate() {
                let t = item_text(c, &m);
                if shown.borrow()[i] == t {
                    continue;
                }
                // The name leads the text, so the item keeps its place.
                if let Some(item) = &items[i] {
                    list.set_item_text(item, &t);
                }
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
        list.on_selection_changed(move |_| r());
    }
    {
        let (cmds, map, r, selected_cmd) = (cmds.clone(), map.clone(), refresh.clone(), selected_cmd.clone());
        add.on_click(move |_| {
            let Some(c) = selected_cmd() else {
                with(|s| s.say("Choose a command first (not a category)"));
                return;
            };
            let Some(combo) = capture(&dlg, &c.name) else { return };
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
            list.set_focus();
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
    if let Some((first_branch, _)) = list.get_first_child(&tree_root) {
        list.select_item(&first_branch);
    }
    refresh();
    list.set_focus();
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
