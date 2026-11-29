//! Mail Attach (John 29 Nov: "Command plugin:dialog|open not allowed by ACL"). The picker is opened in Rust; the remote window gets ONE
//! narrow command and no dialog or file-system permission, so a page can never ask the app to read a path of its choosing.
//! std-only, like tests/acl.rs.
use std::fs;

#[test]
fn the_pick_command_is_registered_listed_and_granted() {
    let main = fs::read_to_string("src/main.rs").unwrap();
    assert!(main.contains("pick_attachment_files,"), "not in generate_handler!");
    assert!(main.contains("tauri_plugin_dialog::init()"), "dialog plugin not initialised");
    assert!(fs::read_to_string("build.rs").unwrap().contains("\"pick_attachment_files\""));
    assert!(fs::read_to_string("capabilities/default.json").unwrap().contains("\"allow-pick-attachment-files\""));
}

#[test]
fn the_remote_window_gets_no_dialog_or_fs_permission() {
    let cap = fs::read_to_string("capabilities/default.json").unwrap();
    assert!(!cap.contains("dialog:"), "a page could open pickers/messages itself");
    assert!(!cap.contains("fs:"), "a page could read or write files");
}

#[test]
fn there_is_no_read_this_path_command() {
    let main = fs::read_to_string("src/main.rs").unwrap();
    let attach = fs::read_to_string("src/attach.rs").unwrap();
    for src in [&main, &attach] {
        assert!(!src.contains("read_picked_file"), "a page-supplied path must never be read");
    }
}

#[test]
fn the_command_is_origin_guarded_and_size_limited() {
    let main = fs::read_to_string("src/main.rs").unwrap();
    let i = main.find("async fn pick_attachment_files").unwrap();
    assert!(main[i..i + 700].contains("from_app_origin"), "no origin guard");
    let attach = fs::read_to_string("src/attach.rs").unwrap();
    assert!(attach.contains("MAX_FILE_BYTES") && attach.contains("MAX_TOTAL_BYTES"));
}
