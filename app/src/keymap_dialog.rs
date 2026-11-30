//! Options > Keyboard Shortcuts: change any command's shortcuts, or load
//! the GoldWave or Sound Forge layout. Every control is labelled; the list
//! items read "Category, Command: keys".

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use wxdragon::prelude::*;

use crate::keymap::{self, Combo, Command, Keymap};
use crate::state::with;

fn item_text(c: &Command, map: &Keymap) -> String {
    let keys = map.keys_text(&c.id);
    let keys = if keys.is_empty() { "no shortcut".to_string() } else { keys };
    format!("{}, {}: {keys}", c.category, c.name)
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
    let items: Vec<String> = cmds.iter().map(|c| item_text(c, &map.borrow())).collect();
    let refs: Vec<&str> = items.iter().map(String::as_str).collect();
    let list = ListBox::builder(&dlg).with_size(Size::new(520, 300)).build();
    list.set_items(&refs);
    list.set_accessibility_label("Commands");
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
        let (cmds, map) = (cmds.clone(), map.clone());
        move || {
            let m = map.borrow();
            for (i, c) in cmds.iter().enumerate() {
                let t = item_text(c, &m);
                if list.get_string(i as u32).as_deref() != Some(t.as_str()) {
                    list.set_string(i as u32, &t);
                }
            }
            keys.clear();
            if let Some(c) = list.get_selection().and_then(|i| cmds.get(i as usize)) {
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
        let (cmds, map, r) = (cmds.clone(), map.clone(), refresh.clone());
        add.on_click(move |_| {
            let Some(c) = list.get_selection().and_then(|i| cmds.get(i as usize)) else {
                with(|s| s.say("Choose a command first"));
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
        let (cmds, map, r) = (cmds.clone(), map.clone(), refresh.clone());
        remove.on_click(move |_| {
            let Some(c) = list.get_selection().and_then(|i| cmds.get(i as usize)) else { return };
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

    list.set_selection(0, true);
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
