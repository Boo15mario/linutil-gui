use crate::cli::Args;
use crate::theme::Theme;
#[cfg(feature = "tips")]
use crate::tips;
use gtk::glib::source::timeout_add_local;
use gtk::glib::{ControlFlow, Propagation};
use gtk4 as gtk;
use linutil_core::{Command, Config, ListNode, TabList};
#[cfg(unix)]
use nix::{
    sys::signal::{kill, killpg, Signal},
    unistd::{Pid, Uid},
};
use portable_pty::{CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use std::{
    cell::RefCell,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use time::{macros::format_description, OffsetDateTime};
use vte4::prelude::*;

const APP_ID: &str = "com.christitustech.linutil";
const ROOT_WARNING: &str = "WARNING: You are running this utility as root!\n\
This means you have full system access and commands can potentially damage your system if used incorrectly.\n\
Please proceed with caution and make sure you understand what each script does before executing it.";

struct AppState {
    tabs: TabList,
    theme: Theme,
    current_tab: usize,
    visit_stack: Vec<linutil_core::ego_tree::NodeId>,
    filter: String,
    entries: Vec<ListEntry>,
    multi_select: bool,
    skip_confirmation: bool,
    _size_bypass: bool,
    pending_auto_execute: Vec<Rc<ListNode>>,
}

#[derive(Clone)]
struct ListEntry {
    node_id: Option<linutil_core::ego_tree::NodeId>,
    node: Option<Rc<ListNode>>,
    has_children: bool,
    is_up_dir: bool,
}

struct CommandRunner {
    /// Raw bytes from the PTY, kept whole for the log.
    output: Arc<Mutex<Vec<u8>>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// The shell's PID, which is also its process group ID.
    pid: Option<i32>,
    stop_requests: u8,
    exit_code: Arc<Mutex<Option<u32>>>,
    pty_master: Box<dyn MasterPty + Send>,
    pty_size: (u16, u16),
}

pub fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let app = gtk::Application::builder().application_id(APP_ID).build();
    let args = Rc::new(args);

    app.connect_activate(move |app| {
        build_ui(app, args.clone());
    });

    // clap already parsed the arguments; GTK would reject them as unknown options.
    app.run_with_args::<&str>(&[]);
    Ok(())
}

fn build_ui(app: &gtk::Application, args: Rc<Args>) {
    let tabs = linutil_core::get_tabs(!args.override_validation);
    let root_id = tabs[0].tree.root().id();

    let mut skip_confirmation = args.skip_confirmation;
    let mut size_bypass = args.size_bypass;
    let mut pending_auto_execute = Vec::new();

    if let Some(config_path) = &args.config {
        let config = Config::read_config(config_path, &tabs);
        skip_confirmation = skip_confirmation || config.skip_confirmation;
        size_bypass = size_bypass || config.size_bypass;
        pending_auto_execute = config.auto_execute_commands;
    }

    let state = Rc::new(RefCell::new(AppState {
        tabs,
        theme: args.theme,
        current_tab: 0,
        visit_stack: vec![root_id],
        filter: String::new(),
        entries: Vec::new(),
        multi_select: false,
        skip_confirmation,
        _size_bypass: size_bypass,
        pending_auto_execute,
    }));

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title(window_title())
        .default_width(1100)
        .default_height(720)
        .build();

    let root_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root_box.set_margin_top(12);
    root_box.set_margin_bottom(12);
    root_box.set_margin_start(12);
    root_box.set_margin_end(12);

    let top_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let back_button = gtk::Button::with_label("Back");
    back_button.update_property(&[
        gtk::accessible::Property::Label("Back"),
        gtk::accessible::Property::Description(
            "Go back to the previous view or clear the current search.",
        ),
    ]);
    let multi_select_toggle = gtk::ToggleButton::with_label("Multi-select");
    multi_select_toggle.update_property(&[
        gtk::accessible::Property::Label("Multi-select"),
        gtk::accessible::Property::Description("Toggle selecting multiple commands at once."),
    ]);
    let search_entry = gtk::SearchEntry::new();
    search_entry.set_hexpand(true);
    search_entry.set_placeholder_text(Some("Search commands"));
    search_entry.update_property(&[
        gtk::accessible::Property::Label("Search commands"),
        gtk::accessible::Property::Description("Type to filter commands by name."),
        gtk::accessible::Property::Placeholder("Search commands"),
    ]);
    let run_button = gtk::Button::with_label("Run");
    run_button.set_sensitive(false);
    run_button.update_property(&[
        gtk::accessible::Property::Label("Run"),
        gtk::accessible::Property::Description("Run the selected command(s)."),
    ]);
    top_bar.append(&back_button);
    top_bar.append(&multi_select_toggle);
    top_bar.append(&search_entry);
    top_bar.append(&run_button);
    let help_button = gtk::Button::with_label("Help");
    help_button.update_property(&[
        gtk::accessible::Property::Label("Help"),
        gtk::accessible::Property::Description("Show help and keyboard shortcuts. Shortcut: F1."),
    ]);
    top_bar.append(&help_button);

    let content_box = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    content_box.set_hexpand(true);
    content_box.set_vexpand(true);

    let tab_list = gtk::ListBox::new();
    tab_list.set_selection_mode(gtk::SelectionMode::Single);
    tab_list.add_css_class("tab-list");
    tab_list.set_focusable(true);
    tab_list.update_property(&[
        gtk::accessible::Property::Label("Tab list"),
        gtk::accessible::Property::Description("Select a tab to change command categories."),
    ]);
    let state_ref = state.borrow();
    for tab in state_ref.tabs.iter() {
        let label = gtk::Label::new(Some(&format!(
            "{} {}",
            state_ref.theme.tab_icon(),
            tab.name
        )));
        label.set_xalign(0.0);
        let row = gtk::ListBoxRow::new();
        row.update_property(&[gtk::accessible::Property::Label(&format!(
            "Tab: {}",
            tab.name
        ))]);
        row.set_child(Some(&label));
        tab_list.append(&row);
    }
    drop(state_ref);
    tab_list.select_row(tab_list.row_at_index(0).as_ref());

    let tab_scroll = gtk::ScrolledWindow::new();
    tab_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    tab_scroll.set_min_content_width(240);
    tab_scroll.set_vexpand(true);
    tab_scroll.set_child(Some(&tab_list));

    let right_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    right_box.set_hexpand(true);
    right_box.set_vexpand(true);
    let path_label = gtk::Label::new(None);
    path_label.set_xalign(0.0);
    path_label.add_css_class("path-label");
    path_label.update_property(&[
        gtk::accessible::Property::Label("Current path"),
        gtk::accessible::Property::Description("Shows the current category path."),
    ]);

    let list_box = gtk::ListBox::new();
    list_box.set_selection_mode(gtk::SelectionMode::Single);
    list_box.set_focusable(true);
    list_box.update_property(&[
        gtk::accessible::Property::Label("Command list"),
        gtk::accessible::Property::Description("Select a command to view details and run it."),
    ]);
    let list_scroll = gtk::ScrolledWindow::new();
    list_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    list_scroll.set_hexpand(true);
    list_scroll.set_vexpand(true);
    list_scroll.set_child(Some(&list_box));

    let info_label = gtk::Label::new(Some("Select a command to view its description."));
    info_label.set_xalign(0.0);
    info_label.set_wrap(true);
    info_label.update_property(&[
        gtk::accessible::Property::Label("Command description"),
        gtk::accessible::Property::Description("Displays details about the selected command."),
    ]);

    #[cfg(feature = "tips")]
    let tip_label = {
        let tip = tips::get_random_tip();
        let label = gtk::Label::new(Some(&format!("Tip: {tip}")));
        label.set_xalign(0.0);
        label.set_wrap(true);
        label.update_property(&[
            gtk::accessible::Property::Label("Tip"),
            gtk::accessible::Property::Description("Displays a usage tip."),
        ]);
        label
    };

    right_box.append(&path_label);
    right_box.append(&list_scroll);
    right_box.append(&info_label);
    #[cfg(feature = "tips")]
    right_box.append(&tip_label);

    content_box.append(&tab_scroll);
    content_box.append(&right_box);
    root_box.append(&top_bar);
    root_box.append(&content_box);
    window.set_child(Some(&root_box));

    refresh_list(
        state.clone(),
        &list_box,
        &path_label,
        &run_button,
        &back_button,
        &info_label,
    );

    #[cfg(unix)]
    if !args.bypass_root && Uid::effective().is_root() {
        show_info_dialog(window.upcast_ref(), "Root User Warning", ROOT_WARNING);
    }

    let state_clone = state.clone();
    let list_box_clone = list_box.clone();
    let path_label_clone = path_label.clone();
    let run_button_clone = run_button.clone();
    let back_button_clone = back_button.clone();
    let info_label_clone = info_label.clone();
    tab_list.connect_row_selected(move |_, row| {
        let Some(row) = row else { return };
        let mut state = state_clone.borrow_mut();
        let new_tab = row.index() as usize;
        if new_tab == state.current_tab {
            return;
        }
        state.current_tab = new_tab;
        state.visit_stack.clear();
        let root_id = state.tabs[new_tab].tree.root().id();
        state.visit_stack.push(root_id);
        state.filter.clear();
        drop(state);
        refresh_list(
            state_clone.clone(),
            &list_box_clone,
            &path_label_clone,
            &run_button_clone,
            &back_button_clone,
            &info_label_clone,
        );
    });

    let state_clone = state.clone();
    let list_box_clone = list_box.clone();
    let path_label_clone = path_label.clone();
    let run_button_clone = run_button.clone();
    let back_button_clone = back_button.clone();
    let info_label_clone = info_label.clone();
    search_entry.connect_changed(move |entry| {
        let mut state = state_clone.borrow_mut();
        state.filter = entry.text().trim().to_string();
        drop(state);
        refresh_list(
            state_clone.clone(),
            &list_box_clone,
            &path_label_clone,
            &run_button_clone,
            &back_button_clone,
            &info_label_clone,
        );
    });

    let state_clone = state.clone();
    let list_box_clone = list_box.clone();
    let path_label_clone = path_label.clone();
    let run_button_clone = run_button.clone();
    let back_button_clone = back_button.clone();
    let info_label_clone = info_label.clone();
    let search_entry_clone = search_entry.clone();
    back_button.connect_clicked(move |_| {
        let mut state = state_clone.borrow_mut();
        if !state.filter.is_empty() {
            state.filter.clear();
            search_entry_clone.set_text("");
        } else if state.visit_stack.len() > 1 {
            state.visit_stack.pop();
        }
        drop(state);
        refresh_list(
            state_clone.clone(),
            &list_box_clone,
            &path_label_clone,
            &run_button_clone,
            &back_button_clone,
            &info_label_clone,
        );
    });

    let state_clone = state.clone();
    let list_box_clone = list_box.clone();
    let path_label_clone = path_label.clone();
    let run_button_clone = run_button.clone();
    let back_button_clone = back_button.clone();
    let info_label_clone = info_label.clone();
    multi_select_toggle.connect_toggled(move |toggle| {
        let mut state = state_clone.borrow_mut();
        state.multi_select = toggle.is_active();
        drop(state);
        refresh_list(
            state_clone.clone(),
            &list_box_clone,
            &path_label_clone,
            &run_button_clone,
            &back_button_clone,
            &info_label_clone,
        );
    });

    let state_clone = state.clone();
    let info_label_clone = info_label.clone();
    let run_button_clone = run_button.clone();
    list_box.connect_selected_rows_changed(move |list| {
        let state = state_clone.borrow();
        let (desc, has_command) = describe_selection(&state, &list.selected_rows());
        run_button_clone.set_sensitive(has_command);
        info_label_clone.set_text(
            desc.as_deref()
                .unwrap_or("Select a command to view its description."),
        );
    });

    let search_entry_clone = search_entry.clone();
    let list_box_clone = list_box.clone();
    let tab_list_clone = tab_list.clone();
    let run_button_clone = run_button.clone();
    let back_button_clone = back_button.clone();
    let help_button_clone = help_button.clone();
    let window_for_keys = window.clone();
    let key_controller = gtk::EventControllerKey::new();
    key_controller.connect_key_pressed(move |_, key, _, modifiers| {
        let ctrl = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
        let alt = modifiers.contains(gtk::gdk::ModifierType::ALT_MASK);
        let key_char = key.to_unicode().map(|c| c.to_ascii_lowercase());

        if key == gtk::gdk::Key::F1 {
            help_button_clone.emit_clicked();
            return Propagation::Stop;
        }
        if ctrl && key == gtk::gdk::Key::question {
            show_shortcuts_dialog(window_for_keys.upcast_ref());
            return Propagation::Stop;
        }
        if ctrl && key_char == Some('f') {
            search_entry_clone.grab_focus();
            search_entry_clone.select_region(0, -1);
            return Propagation::Stop;
        }
        if ctrl && key_char == Some('l') {
            list_box_clone.grab_focus();
            return Propagation::Stop;
        }
        if ctrl && key_char == Some('t') {
            tab_list_clone.grab_focus();
            return Propagation::Stop;
        }
        if ctrl && key_char == Some('r') {
            run_button_clone.emit_clicked();
            return Propagation::Stop;
        }
        if alt && key.name().as_deref() == Some("Left") {
            back_button_clone.emit_clicked();
            return Propagation::Stop;
        }
        if key.name().as_deref() == Some("Escape") && !search_entry_clone.text().is_empty() {
            search_entry_clone.set_text("");
            search_entry_clone.grab_focus();
            return Propagation::Stop;
        }
        Propagation::Proceed
    });
    window.add_controller(key_controller);

    let window_clone = window.clone();
    help_button.connect_clicked(move |_| show_help_dialog(window_clone.upcast_ref()));

    let state_clone = state.clone();
    let window_clone = window.clone();
    let list_box_clone = list_box.clone();
    run_button.connect_clicked(move |_| {
        let state = state_clone.borrow();
        let selection = list_box_clone.selected_rows();
        let (commands, rejected) = collect_selected_commands(&state, &selection);
        drop(state);
        if !rejected.is_empty() {
            show_info_dialog(
                window_clone.upcast_ref(),
                "Some commands were skipped",
                &format!(
                    "These commands do not support multi-select and were skipped:\n{}",
                    rejected.join(", ")
                ),
            );
        }
        if commands.is_empty() {
            show_info_dialog(
                window_clone.upcast_ref(),
                "No command selected",
                "Select a command to run.",
            );
            return;
        }
        let skip_confirmation = state_clone.borrow().skip_confirmation;
        confirm_and_run(window_clone.upcast_ref(), commands, skip_confirmation);
    });

    let state_clone = state.clone();
    let window_clone = window.clone();
    let list_box_clone = list_box.clone();
    let path_label_clone = path_label.clone();
    let run_button_clone = run_button.clone();
    let back_button_clone = back_button.clone();
    let info_label_clone = info_label.clone();
    list_box.connect_row_activated(move |_, row| {
        let mut state = state_clone.borrow_mut();
        let idx = row.index() as usize;
        let Some(entry) = state.entries.get(idx).cloned() else {
            return;
        };
        if entry.is_up_dir {
            if state.visit_stack.len() > 1 {
                state.visit_stack.pop();
            }
            drop(state);
            refresh_list(
                state_clone.clone(),
                &list_box_clone,
                &path_label_clone,
                &run_button_clone,
                &back_button_clone,
                &info_label_clone,
            );
            return;
        }
        if entry.has_children && state.filter.is_empty() {
            if let Some(node_id) = entry.node_id {
                state.visit_stack.push(node_id);
            }
            drop(state);
            refresh_list(
                state_clone.clone(),
                &list_box_clone,
                &path_label_clone,
                &run_button_clone,
                &back_button_clone,
                &info_label_clone,
            );
            return;
        }
        let Some(node) = entry.node else { return };
        drop(state);
        let skip_confirmation = state_clone.borrow().skip_confirmation;
        confirm_and_run(window_clone.upcast_ref(), vec![node], skip_confirmation);
    });

    let state_clone = state.clone();
    let window_clone = window.clone();
    gtk::glib::idle_add_local_once(move || {
        let mut state = state_clone.borrow_mut();
        if !state.pending_auto_execute.is_empty() {
            let commands = std::mem::take(&mut state.pending_auto_execute);
            let skip_confirmation = state.skip_confirmation;
            drop(state);
            confirm_and_run(window_clone.upcast_ref(), commands, skip_confirmation);
        }
    });

    window.present();
}

fn window_title() -> String {
    format!("Linux Toolbox - {}", env!("CARGO_PKG_VERSION"))
}

fn refresh_list(
    state: Rc<RefCell<AppState>>,
    list_box: &gtk::ListBox,
    path_label: &gtk::Label,
    run_button: &gtk::Button,
    back_button: &gtk::Button,
    info_label: &gtk::Label,
) {
    let (entries, theme, multi_select, path_text, back_enabled) = {
        let mut state = state.borrow_mut();
        build_entries(&mut state);
        let entries = state.entries.clone();
        let theme = state.theme;
        let multi_select = state.multi_select;
        let path_text = path_label_text(&state);
        let back_enabled = !state.filter.is_empty() || state.visit_stack.len() > 1;
        (entries, theme, multi_select, path_text, back_enabled)
    };

    clear_list_box(list_box);
    for entry in &entries {
        let label = gtk::Label::new(Some(&format_entry(theme, multi_select, entry)));
        label.set_xalign(0.0);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&label));
        list_box.append(&row);
    }

    list_box.set_selection_mode(if multi_select {
        gtk::SelectionMode::Multiple
    } else {
        gtk::SelectionMode::Single
    });

    path_label.set_text(&path_text);
    back_button.set_sensitive(back_enabled);
    run_button.set_sensitive(false);
    info_label.set_text("Select a command to view its description.");
}

fn build_entries(state: &mut AppState) {
    state.entries.clear();
    if state.filter.is_empty() {
        if state.visit_stack.len() > 1 {
            state.entries.push(ListEntry {
                node_id: None,
                node: None,
                has_children: false,
                is_up_dir: true,
            });
        }
        let node_id = *state.visit_stack.last().unwrap();
        let tree = &state.tabs[state.current_tab].tree;
        let node = tree.get(node_id).unwrap();
        for child in node.children() {
            state.entries.push(ListEntry {
                node_id: Some(child.id()),
                node: Some(child.value().clone()),
                has_children: child.has_children(),
                is_up_dir: false,
            });
        }
    } else {
        let query = state.filter.to_lowercase();
        for tab in state.tabs.iter() {
            let mut stack = vec![tab.tree.root().id()];
            while let Some(node_id) = stack.pop() {
                let node = tab.tree.get(node_id).unwrap();
                if node.value().name.to_lowercase().contains(&query) && !node.has_children() {
                    state.entries.push(ListEntry {
                        node_id: Some(node.id()),
                        node: Some(node.value().clone()),
                        has_children: false,
                        is_up_dir: false,
                    });
                }
                stack.extend(node.children().map(|child| child.id()));
            }
        }
        state.entries.sort_by(|a, b| {
            a.node
                .as_ref()
                .unwrap()
                .name
                .cmp(&b.node.as_ref().unwrap().name)
        });
    }
}

fn format_entry(theme: Theme, multi_select: bool, entry: &ListEntry) -> String {
    if entry.is_up_dir {
        return ".. (Up)".to_string();
    }
    let Some(node) = &entry.node else {
        return String::new();
    };
    if entry.has_children {
        format!("{} {}", theme.dir_icon(), node.name)
    } else if multi_select && !node.multi_select {
        format!("{} {} (single only)", theme.cmd_icon(), node.name)
    } else {
        format!("{} {}", theme.cmd_icon(), node.name)
    }
}

fn path_label_text(state: &AppState) -> String {
    if !state.filter.is_empty() {
        return "Search results".to_string();
    }
    let tab_name = &state.tabs[state.current_tab].name;
    let tree = &state.tabs[state.current_tab].tree;
    let mut parts = vec![tab_name.clone()];
    for node_id in state.visit_stack.iter().skip(1) {
        if let Some(node) = tree.get(*node_id) {
            parts.push(node.value().name.clone());
        }
    }
    parts.join(" / ")
}

fn describe_selection(state: &AppState, rows: &[gtk::ListBoxRow]) -> (Option<String>, bool) {
    if rows.is_empty() {
        return (None, false);
    }
    let mut has_command = false;
    for row in rows {
        let idx = row.index() as usize;
        let Some(entry) = state.entries.get(idx) else {
            continue;
        };
        if entry.is_up_dir || entry.has_children {
            continue;
        }
        if let Some(node) = &entry.node {
            has_command = true;
            let desc = if node.description.is_empty() {
                format!("Command: {}", node.name)
            } else {
                format!("{}: {}", node.name, node.description)
            };
            return (Some(desc), has_command);
        }
    }
    (None, has_command)
}

fn collect_selected_commands(
    state: &AppState,
    rows: &[gtk::ListBoxRow],
) -> (Vec<Rc<ListNode>>, Vec<String>) {
    let mut commands = Vec::new();
    let mut rejected = Vec::new();
    let multiple = rows.len() > 1;

    for row in rows {
        let idx = row.index() as usize;
        let Some(entry) = state.entries.get(idx) else {
            continue;
        };
        if entry.is_up_dir || entry.has_children {
            continue;
        }
        let Some(node) = &entry.node else { continue };
        if multiple && !node.multi_select {
            rejected.push(node.name.clone());
        } else {
            commands.push(node.clone());
        }
    }
    (commands, rejected)
}

fn confirm_and_run(parent: &gtk::Window, commands: Vec<Rc<ListNode>>, skip: bool) {
    if skip {
        if let Some(app) = parent.application() {
            open_command_window(&app, commands);
        }
        return;
    }

    let names = commands
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let message = format!("Run the following command(s)?\n{names}");
    let parent = parent.clone();
    let parent_clone = parent.clone();
    let (dialog, run_button, cancel_button) =
        build_confirmation_dialog(&parent_clone, "Confirm Commands", &message);
    let dialog_clone = dialog.clone();
    let commands_clone = commands.clone();
    run_button.connect_clicked(move |_| {
        dialog_clone.close();
        if let Some(app) = parent_clone.application() {
            open_command_window(&app, commands_clone.clone());
        }
    });
    let dialog_clone = dialog.clone();
    cancel_button.connect_clicked(move |_| {
        dialog_clone.close();
    });
}

fn build_confirmation_dialog(
    parent: &gtk::Window,
    title: &str,
    message: &str,
) -> (gtk::Window, gtk::Button, gtk::Button) {
    let dialog = gtk::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .default_width(420)
        .default_height(180)
        .build();
    dialog.set_accessible_role(gtk::AccessibleRole::AlertDialog);
    dialog.update_property(&[
        gtk::accessible::Property::Label(title),
        gtk::accessible::Property::Description(message),
    ]);

    let box_root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    box_root.set_margin_top(12);
    box_root.set_margin_bottom(12);
    box_root.set_margin_start(12);
    box_root.set_margin_end(12);
    let label = gtk::TextView::new();
    label.set_editable(false);
    label.set_cursor_visible(false);
    label.set_wrap_mode(gtk::WrapMode::WordChar);
    label.set_focusable(true);
    label.set_accessible_role(gtk::AccessibleRole::TextBox);
    label.buffer().set_text(message);
    label.update_property(&[
        gtk::accessible::Property::Label("Commands to run"),
        gtk::accessible::Property::Description(message),
        gtk::accessible::Property::ReadOnly(true),
    ]);

    let button_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    button_box.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let run = gtk::Button::with_label("Run");
    cancel.update_property(&[
        gtk::accessible::Property::Label("Cancel"),
        gtk::accessible::Property::Description("Cancel running the selected commands."),
    ]);
    run.update_property(&[
        gtk::accessible::Property::Label("Run"),
        gtk::accessible::Property::Description("Run the selected commands."),
    ]);
    button_box.append(&cancel);
    button_box.append(&run);

    box_root.append(&label);
    box_root.append(&button_box);
    dialog.set_child(Some(&box_root));
    dialog.update_relation(&[
        gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()]),
        gtk::accessible::Relation::DescribedBy(&[label.upcast_ref()]),
    ]);
    dialog.set_default_widget(Some(&run));
    gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&label));
    dialog.present();
    (dialog, run, cancel)
}

fn show_info_dialog(parent: &gtk::Window, title: &str, message: &str) {
    let (dialog, buttons) = build_text_dialog(parent, title, message, 420, 180);
    dialog.set_accessible_role(gtk::AccessibleRole::AlertDialog);
    add_close_button(&dialog, &buttons);
    dialog.present();
}

const HELP_TEXT: &str = "\
Linutil is a toolbox of setup and maintenance scripts for Linux.

BROWSING
- The tab list on the left holds the categories. Pick one to see its commands.
- In the command list, folders open into more commands. Choose \"..\" or press Back to go up.
- Type in the search box to filter commands by name across the whole tab.
- The panel below the list describes the selected command.

RUNNING COMMANDS
- Activate a command, or select it and press Run. You are asked to confirm first.
- Turn on Multi-select to choose several commands and run them in order. Commands that
  cannot be combined are skipped and listed.
- If one command fails, the rest still run, and the result reports the failure.

THE COMMAND WINDOW
- Output appears in a terminal. Type into it to answer prompts, including sudo passwords.
  The input box below it sends a whole line at once, if you prefer.
- Stop asks the command and everything it started to end. If it does not, press
  Force Stop to end it immediately.
- Save Log writes the output as plain text to a private file in your temporary folder.

SAFETY
- Many scripts change your system and ask for administrator rights. Read the description
  before running a command.
- Running Linutil itself as root shows a warning.

COMMAND-LINE OPTIONS
  -c, --config <FILE>        Load a config file (auto_execute, skip_confirmation)
  -t, --theme <THEME>        default or compatible
  -y, --skip-confirmation    Run without asking first
  -u, --override-validation  Show commands not meant for this system (unsafe)
  -r, --bypass-root          Skip the root user warning

Press \"Keyboard Shortcuts\" below for the list of keys.";

const SHORTCUTS_TEXT: &str = "\
MAIN WINDOW
  F1                  Help
  Ctrl+?              Keyboard shortcuts
  Ctrl+F              Search commands
  Ctrl+L              Go to the command list
  Ctrl+T              Go to the tab list
  Ctrl+R              Run the selected command(s)
  Enter               Open a folder, or run a command
  Alt+Left            Back to the previous folder
  Escape              Clear the search
  Up / Down           Move through a list
  Tab / Shift+Tab     Move between areas

MULTI-SELECT (when turned on)
  Ctrl+Space          Select or deselect the focused command
  Shift+Up / Down     Extend the selection

COMMAND WINDOW
  Ctrl+Shift+K        Stop (press again to force)
  Ctrl+Shift+S        Save log
  Ctrl+Shift+W        Close the window
  Ctrl+Shift+I        Go to the input box
  Ctrl+Shift+O        Go to the terminal
  Ctrl+C              Interrupt the command (in the terminal)
  Ctrl+K/S/W/I/O also work when focus is outside the terminal.
  Inside the terminal those keys go to the running program.

DIALOGS
  Escape              Close
  Tab                 Move between text and buttons
  Up / Down           Read the text line by line";

fn show_help_dialog(parent: &gtk::Window) {
    let (dialog, buttons) = build_text_dialog(parent, "Help", HELP_TEXT, 720, 560);
    let shortcuts = gtk::Button::with_label("Keyboard Shortcuts");
    shortcuts.update_property(&[
        gtk::accessible::Property::Label("Keyboard shortcuts"),
        gtk::accessible::Property::Description("Show the list of keyboard shortcuts."),
    ]);
    let dialog_clone = dialog.clone();
    shortcuts.connect_clicked(move |_| show_shortcuts_dialog(dialog_clone.upcast_ref()));
    buttons.append(&shortcuts);
    add_close_button(&dialog, &buttons);
    dialog.present();
}

fn show_shortcuts_dialog(parent: &gtk::Window) {
    let (dialog, buttons) =
        build_text_dialog(parent, "Keyboard Shortcuts", SHORTCUTS_TEXT, 620, 560);
    add_close_button(&dialog, &buttons);
    dialog.present();
}

/// A modal dialog whose body is a read-only, focusable text box, so keyboard and screen
/// reader users can move through it line by line. Returns the dialog and its button row.
fn build_text_dialog(
    parent: &gtk::Window,
    title: &str,
    text: &str,
    width: i32,
    height: i32,
) -> (gtk::Window, gtk::Box) {
    let dialog = gtk::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .default_width(width)
        .default_height(height)
        .build();
    dialog.set_accessible_role(gtk::AccessibleRole::Dialog);
    dialog.update_property(&[gtk::accessible::Property::Label(title)]);

    let box_root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    box_root.set_margin_top(12);
    box_root.set_margin_bottom(12);
    box_root.set_margin_start(12);
    box_root.set_margin_end(12);

    let text_view = gtk::TextView::new();
    text_view.set_editable(false);
    // A visible caret lets arrow keys move through the text, which screen readers follow.
    text_view.set_cursor_visible(true);
    text_view.set_monospace(true);
    text_view.set_wrap_mode(gtk::WrapMode::WordChar);
    text_view.set_focusable(true);
    text_view.set_accessible_role(gtk::AccessibleRole::TextBox);
    text_view.buffer().set_text(text);
    text_view.update_property(&[
        gtk::accessible::Property::Label(title),
        gtk::accessible::Property::ReadOnly(true),
        gtk::accessible::Property::MultiLine(true),
    ]);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_child(Some(&text_view));
    dialog.update_relation(&[gtk::accessible::Relation::DescribedBy(&[
        text_view.upcast_ref()
    ])]);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    box_root.append(&scroll);
    box_root.append(&buttons);
    dialog.set_child(Some(&box_root));

    let key_controller = gtk::EventControllerKey::new();
    let dialog_clone = dialog.clone();
    key_controller.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape {
            dialog_clone.close();
            return Propagation::Stop;
        }
        Propagation::Proceed
    });
    dialog.add_controller(key_controller);

    let text_view_clone = text_view.clone();
    dialog.connect_show(move |_| {
        text_view_clone.grab_focus();
    });

    (dialog, buttons)
}

fn add_close_button(dialog: &gtk::Window, buttons: &gtk::Box) {
    let close = gtk::Button::with_label("Close");
    close.update_property(&[gtk::accessible::Property::Label("Close")]);
    let dialog_clone = dialog.clone();
    close.connect_clicked(move |_| dialog_clone.close());
    buttons.append(&close);
}

/// How often the command window pulls new output into the terminal.
const OUTPUT_TICK: Duration = Duration::from_millis(30);
/// Ticks to keep draining output after the command exits, so its last lines are not lost.
const DRAIN_TICKS: u8 = 10;

fn open_command_window(app: &gtk::Application, commands: Vec<Rc<ListNode>>) {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Command Output")
        .default_width(900)
        .default_height(600)
        .build();

    let root_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root_box.set_hexpand(true);
    root_box.set_vexpand(true);
    root_box.set_margin_top(12);
    root_box.set_margin_bottom(12);
    root_box.set_margin_start(12);
    root_box.set_margin_end(12);

    let status_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let status_label = gtk::Label::new(Some("Running..."));
    status_label.set_xalign(0.0);
    status_label.set_hexpand(true);
    status_label.update_property(&[gtk::accessible::Property::Label("Command status")]);
    let stop_button = gtk::Button::with_label("Stop");
    let save_button = gtk::Button::with_label("Save Log");
    let close_button = gtk::Button::with_label("Close");
    stop_button.update_property(&[
        gtk::accessible::Property::Label("Stop"),
        gtk::accessible::Property::Description(
            "Stop the running command and everything it started. Press again to force it.",
        ),
    ]);
    save_button.update_property(&[
        gtk::accessible::Property::Label("Save log"),
        gtk::accessible::Property::Description("Save the command output to a file."),
    ]);
    close_button.update_property(&[gtk::accessible::Property::Label("Close")]);
    status_box.append(&status_label);
    status_box.append(&stop_button);
    status_box.append(&save_button);
    status_box.append(&close_button);

    let terminal = vte4::Terminal::new();
    terminal.set_hexpand(true);
    terminal.set_vexpand(true);
    terminal.set_scrollback_lines(10_000);
    terminal.set_scroll_on_output(true);
    terminal.set_scroll_on_keystroke(true);
    terminal.update_property(&[
        gtk::accessible::Property::Label("Command output"),
        gtk::accessible::Property::Description(
            "Terminal running the command. Type here to answer its prompts.",
        ),
    ]);
    let output_scroll = gtk::ScrolledWindow::new();
    output_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    output_scroll.set_hexpand(true);
    output_scroll.set_vexpand(true);
    output_scroll.set_child(Some(&terminal));

    let input_entry = gtk::Entry::new();
    input_entry.set_placeholder_text(Some("Type input for the command and press Enter"));
    input_entry.update_property(&[
        gtk::accessible::Property::Label("Command input"),
        gtk::accessible::Property::Description(
            "Type input and press Enter to send it to the command.",
        ),
        gtk::accessible::Property::Placeholder("Type input for the command and press Enter"),
    ]);

    root_box.append(&status_box);
    root_box.append(&output_scroll);
    root_box.append(&input_entry);
    window.set_child(Some(&root_box));

    let runner = match CommandRunner::spawn(&commands) {
        Ok(runner) => Rc::new(RefCell::new(runner)),
        Err(err) => {
            status_label.set_text(&format!("Failed to start the command: {err}"));
            stop_button.set_sensitive(false);
            input_entry.set_sensitive(false);
            terminal.set_input_enabled(false);
            let window_clone = window.clone();
            close_button.connect_clicked(move |_| window_clone.close());
            window.present();
            return;
        }
    };

    // Keystrokes typed into the terminal go straight to the command.
    let runner_clone = runner.clone();
    terminal.connect_commit(move |_, text, _| runner_clone.borrow().send_input(text));

    let last_len = Rc::new(RefCell::new(0usize));
    let drain_ticks = Rc::new(RefCell::new(None::<u8>));
    let terminal_clone = terminal.clone();
    let status_label_clone = status_label.clone();
    let stop_button_clone = stop_button.clone();
    let input_entry_clone = input_entry.clone();
    let runner_clone = runner.clone();
    timeout_add_local(OUTPUT_TICK, move || {
        let cols = terminal_clone.column_count();
        let rows = terminal_clone.row_count();
        runner_clone.borrow_mut().resize(cols, rows);

        let chunk = runner_clone
            .borrow()
            .read_output_since(&mut last_len.borrow_mut());
        if !chunk.is_empty() {
            terminal_clone.feed(&chunk);
        }

        let mut drain = drain_ticks.borrow_mut();
        if let Some(remaining) = drain.as_mut() {
            *remaining = remaining.saturating_sub(1);
            return if *remaining == 0 {
                ControlFlow::Break
            } else {
                ControlFlow::Continue
            };
        }

        let runner = runner_clone.borrow();
        if let Some(code) = runner.exit_code() {
            let text = if runner.stop_requested() {
                "Stopped.".to_string()
            } else if code == 0 {
                "Finished successfully.".to_string()
            } else {
                format!("Finished with errors (exit code {code}).")
            };
            status_label_clone.set_text(&text);
            stop_button_clone.set_sensitive(false);
            input_entry_clone.set_sensitive(false);
            terminal_clone.set_input_enabled(false);
            *drain = Some(DRAIN_TICKS);
        }

        ControlFlow::Continue
    });

    let runner_clone = runner.clone();
    let status_label_clone = status_label.clone();
    stop_button.connect_clicked(move |button| {
        if runner_clone.borrow_mut().stop() {
            status_label_clone.set_text("Force stopping...");
            button.set_sensitive(false);
        } else {
            status_label_clone
                .set_text("Stopping... Press Force Stop if the command does not end.");
            button.set_label("Force Stop");
        }
    });

    let runner_clone = runner.clone();
    input_entry.connect_activate(move |entry| {
        let text = entry.text().to_string();
        entry.set_text("");
        if !text.is_empty() {
            runner_clone.borrow().send_input(&format!("{text}\n"));
        }
    });

    let runner_clone = runner.clone();
    let status_label_clone = status_label.clone();
    save_button.connect_clicked(move |_| match runner_clone.borrow().save_log() {
        Ok(path) => status_label_clone.set_text(&format!("Saved log to {path}")),
        Err(err) => status_label_clone.set_text(&format!("Failed to save log: {err}")),
    });

    let window_clone = window.clone();
    close_button.connect_clicked(move |_| window_clone.close());

    // Ctrl+Shift shortcuts work everywhere, even while the terminal has focus. They run in
    // the capture phase so the terminal never sees them. Plain Ctrl shortcuts still work
    // outside the terminal; inside it, keys like Ctrl+S and Ctrl+W belong to the command.
    for (phase, needs_shift) in [
        (gtk::PropagationPhase::Capture, true),
        (gtk::PropagationPhase::Bubble, false),
    ] {
        let input_entry_clone = input_entry.clone();
        let terminal_clone = terminal.clone();
        let stop_button_clone = stop_button.clone();
        let save_button_clone = save_button.clone();
        let close_button_clone = close_button.clone();
        let key_controller = gtk::EventControllerKey::new();
        key_controller.set_propagation_phase(phase);
        key_controller.connect_key_pressed(move |_, key, _, modifiers| {
            let ctrl = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let shift = modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            if !ctrl || shift != needs_shift {
                return Propagation::Proceed;
            }
            match key.to_unicode().map(|c| c.to_ascii_lowercase()) {
                Some('s') => save_button_clone.emit_clicked(),
                Some('w') => close_button_clone.emit_clicked(),
                Some('k') => stop_button_clone.emit_clicked(),
                Some('i') => {
                    input_entry_clone.grab_focus();
                }
                Some('o') => {
                    terminal_clone.grab_focus();
                }
                _ => return Propagation::Proceed,
            }
            Propagation::Stop
        });
        window.add_controller(key_controller);
    }

    window.present();
    terminal.grab_focus();
}

impl CommandRunner {
    fn spawn(commands: &[Rc<ListNode>]) -> Result<Self, Box<dyn std::error::Error>> {
        let pty_system = NativePtySystem::default();
        let mut cmd: CommandBuilder = CommandBuilder::new("sh");
        cmd.arg("-c");

        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("FORCE_COLOR", "1");
        cmd.env("NO_COLOR", "");

        let command_refs: Vec<&Command> = commands.iter().map(|node| &node.command).collect();
        cmd.arg(linutil_core::batch_script(&command_refs));

        let size = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = pty_system.openpty(size)?;

        // portable-pty starts the child in a new session, so its PID is also the ID of the
        // process group holding everything the command starts.
        let mut child = pair.slave.spawn_command(cmd)?;
        let pid = child.process_id().and_then(|pid| i32::try_from(pid).ok());
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_clone = output.clone();
        let exit_code = Arc::new(Mutex::new(None));
        let exit_code_clone = exit_code.clone();

        let mut reader = pair.master.try_clone_reader()?;
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(size) => {
                        if let Ok(mut output) = output_clone.lock() {
                            output.extend_from_slice(&buf[..size]);
                        }
                    }
                }
            }
        });

        thread::spawn(move || {
            let code = child.wait().map(|status| status.exit_code()).unwrap_or(1);
            if let Ok(mut exit_code) = exit_code_clone.lock() {
                *exit_code = Some(code);
            }
        });

        let writer = pair.master.take_writer()?;

        Ok(Self {
            output,
            writer: Arc::new(Mutex::new(writer)),
            pid,
            stop_requests: 0,
            exit_code,
            pty_master: pair.master,
            pty_size: (size.cols, size.rows),
        })
    }

    fn send_input(&self, input: &str) {
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.write_all(input.as_bytes());
            let _ = writer.flush();
        }
    }

    /// Match the PTY to the terminal widget, so programs wrap and redraw at the right width.
    fn resize(&mut self, cols: i64, rows: i64) {
        let (Ok(cols), Ok(rows)) = (u16::try_from(cols), u16::try_from(rows)) else {
            return;
        };
        if cols == 0 || rows == 0 || (cols, rows) == self.pty_size {
            return;
        }
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        if self.pty_master.resize(size).is_ok() {
            self.pty_size = (cols, rows);
        }
    }

    /// Signal the command's whole process group: SIGTERM first, SIGKILL on a second request.
    /// Returns true when this request was the forced one.
    fn stop(&mut self) -> bool {
        self.stop_requests = self.stop_requests.saturating_add(1);
        let force = self.stop_requests > 1;
        let signal = if force {
            Signal::SIGKILL
        } else {
            Signal::SIGTERM
        };
        if let Some(pid) = self.pid {
            let pid = Pid::from_raw(pid);
            // EPERM means part of the group runs as another user, such as a command
            // started through sudo. Signal our own shell too; sudo relays SIGTERM to its
            // command.
            if killpg(pid, signal).is_err() {
                let _ = kill(pid, signal);
            }
        }
        force
    }

    fn stop_requested(&self) -> bool {
        self.stop_requests > 0
    }

    fn save_log(&self) -> Result<String, std::io::Error> {
        let date_format = format_description!("[year]-[month]-[day]-[hour]-[minute]-[second]");
        let stamp = OffsetDateTime::now_local()
            .unwrap_or(OffsetDateTime::now_utc())
            .format(&date_format)
            .unwrap_or_default();
        let text = {
            let output = self.output.lock().unwrap();
            clean_log(&String::from_utf8_lossy(&output))
        };

        // Create a new private file: never follow or overwrite something already at the path.
        let mut last_error = None;
        for attempt in 0..10 {
            let suffix = if attempt == 0 {
                String::new()
            } else {
                format!("-{attempt}")
            };
            let path = std::env::temp_dir().join(format!("linutil_log_{stamp}{suffix}.log"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    file.write_all(text.as_bytes())?;
                    return Ok(path.to_string_lossy().into_owned());
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_error = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_error.unwrap_or_else(|| std::io::Error::other("could not create a log file")))
    }

    fn read_output_since(&self, offset: &mut usize) -> Vec<u8> {
        let output = self.output.lock().unwrap();
        if *offset >= output.len() {
            return Vec::new();
        }
        let chunk = output[*offset..].to_vec();
        *offset = output.len();
        chunk
    }

    fn exit_code(&self) -> Option<u32> {
        *self.exit_code.lock().unwrap()
    }
}

/// Turn raw terminal output into plain text for a log file: drop escape sequences and keep
/// only the final state of lines that were redrawn with carriage returns (progress bars).
fn clean_log(input: &str) -> String {
    let stripped = strip_ansi(input);
    let mut result = String::with_capacity(stripped.len());
    for line in stripped.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = line.rsplit('\r').next().unwrap_or(line);
        result.push_str(line);
        result.push('\n');
    }
    result.truncate(result.trim_end_matches('\n').len());
    result.push('\n');
    result
}

/// Remove CSI (`ESC [ ... final`) and OSC (`ESC ] ... BEL` or `ESC ] ... ESC \`) sequences.
fn strip_ansi(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            result.push(ch);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Two-character sequences such as `ESC (B` or `ESC =`.
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    result
}

fn clear_list_box(list_box: &gtk::ListBox) {
    while let Some(child) = list_box.first_child() {
        list_box.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_log_strips_escapes_and_keeps_redrawn_lines_final() {
        let raw = "\u{1b}[1;32mok\u{1b}[0m\r\n\u{1b}]0;title\u{7}10%\r50%\r100%\r\ndone\r\n";
        assert_eq!(clean_log(raw), "ok\n100%\ndone\n");
    }

    fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn output_text(runner: &CommandRunner) -> String {
        String::from_utf8_lossy(&runner.output.lock().unwrap()).into_owned()
    }

    fn find_text_view(widget: &gtk::Widget) -> Option<gtk::TextView> {
        if let Some(view) = widget.downcast_ref::<gtk::TextView>() {
            return Some(view.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(view) = find_text_view(&current) {
                return Some(view);
            }
            child = current.next_sibling();
        }
        None
    }

    fn find_button(widget: &gtk::Widget, label: &str) -> Option<gtk::Button> {
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if button.label().as_deref() == Some(label) {
                return Some(button.clone());
            }
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(button) = find_button(&current, label) {
                return Some(button);
            }
            child = current.next_sibling();
        }
        None
    }

    fn open_window_titled(title: &str) -> Option<gtk::Window> {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.title().as_deref() == Some(title) && w.is_visible())
    }

    /// Needs a display, so it is skipped in CI.
    #[test]
    fn help_dialog_opens_shortcuts_and_both_are_read_only() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
            eprintln!("skipped: no display");
            return;
        }
        gtk::init().unwrap();
        let parent = gtk::Window::new();
        show_help_dialog(&parent);

        let help = open_window_titled("Help").expect("help dialog is open");
        let help_text = find_text_view(help.upcast_ref()).unwrap();
        assert!(!help_text.is_editable());
        assert!(help_text
            .buffer()
            .text(
                &help_text.buffer().start_iter(),
                &help_text.buffer().end_iter(),
                false
            )
            .contains("RUNNING COMMANDS"));

        find_button(help.upcast_ref(), "Keyboard Shortcuts")
            .expect("help has a shortcuts button")
            .emit_clicked();
        let shortcuts = open_window_titled("Keyboard Shortcuts").expect("shortcuts dialog is open");
        assert_eq!(shortcuts.transient_for().as_ref(), Some(&help));
        let shortcuts_text = find_text_view(shortcuts.upcast_ref()).unwrap();
        assert!(!shortcuts_text.is_editable());
        let buffer = shortcuts_text.buffer();
        assert!(buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .contains("Ctrl+Shift+K"));

        shortcuts.close();
        help.close();
    }

    #[test]
    fn stop_ends_background_work_too() {
        let node = Rc::new(ListNode {
            name: "test".to_string(),
            description: String::new(),
            command: Command::Raw("sleep 60 & echo \"bg=$!\"; wait".to_string()),
            task_list: String::new(),
            multi_select: false,
        });
        let mut runner = CommandRunner::spawn(&[node]).unwrap();
        assert!(wait_for(|| output_text(&runner).contains("bg=")));
        let text = output_text(&runner);
        let bg_pid: i32 = text
            .split("bg=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|pid| pid.parse().ok())
            .unwrap();

        assert!(!runner.stop());
        assert!(wait_for(|| runner.exit_code().is_some()));
        assert!(runner.stop_requested());
        // The background sleep was in the same process group, so it is gone as well.
        assert!(wait_for(|| kill(Pid::from_raw(bg_pid), None).is_err()));
    }

    #[test]
    fn batch_failure_is_reported_in_exit_code() {
        let nodes = ["exit 4", "echo after"].map(|cmd| {
            Rc::new(ListNode {
                name: cmd.to_string(),
                description: String::new(),
                command: Command::Raw(cmd.to_string()),
                task_list: String::new(),
                multi_select: false,
            })
        });
        let runner = CommandRunner::spawn(&nodes).unwrap();
        assert!(wait_for(|| runner.exit_code().is_some()));
        assert_eq!(runner.exit_code(), Some(4));
        assert!(wait_for(|| output_text(&runner).contains("after")));
    }
}
