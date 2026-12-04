//! EVO-BUG-21122: the X button quits by default; only a saved `tray` choice hides the window. std-only, like tests/park_wiring.rs.
use std::fs;

#[test]
fn x_quits_unless_the_saved_choice_is_tray() {
    let src = fs::read_to_string("src/main.rs").unwrap();
    assert!(src.contains("mod close_behavior;"));
    let close = src.find("tauri::WindowEvent::CloseRequested").expect("close handler");
    let body = &src[close..close + 900];
    assert!(body.contains("close_behavior::read("), "the saved choice is read");
    assert!(body.contains("CloseBehavior::KeepInTray"), "tray is the opt-in branch");
    let tray_at = body.find("KeepInTray").unwrap();
    let prevent_at = body.find("api.prevent_close()").expect("prevent_close only in the tray branch");
    assert!(prevent_at > tray_at, "prevent_close must sit inside the tray branch, never before it");
    assert!(body.contains("if keep {"), "the hide branch must depend on the saved choice, not a constant");
    assert!(body.contains("== close_behavior::CloseBehavior::KeepInTray).unwrap_or(false)"), "no saved choice or an unreadable folder means quit");
    assert!(body.contains("exit(0)"), "the default branch really exits");
}
