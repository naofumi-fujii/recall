use arboard::Clipboard;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Listener, LogicalPosition, Manager};

#[cfg(target_os = "macos")]
use block2::StackBlock;
#[cfg(target_os = "macos")]
use objc2_app_kit::{
    NSEvent, NSEventMask, NSEventModifierFlags, NSRunningApplication, NSWorkspace,
};
#[cfg(target_os = "macos")]
use objc2_foundation::NSRunLoop;
#[cfg(target_os = "macos")]
use std::ptr::NonNull;
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardEntry {
    pub timestamp: DateTime<Local>,
    pub content: String,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HistoryResponse {
    pub entries: Vec<ClipboardEntry>,
    pub max_entries: usize,
}

const MAX_HISTORY_ENTRIES: usize = 200;
/// Longest clipboard text that is stored. Longer text is left out of the history.
const MAX_ENTRY_BYTES: usize = 1024 * 1024;
/// Total text size of all unpinned entries. Pinned entries are not counted.
const MAX_UNPINNED_BYTES: usize = 10 * 1024 * 1024;
const DOUBLE_TAP_THRESHOLD_MS: u128 = 400;

/// Held by write_history, because every write uses the same temporary file.
static HISTORY_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(target_os = "macos")]
static PREVIOUS_APP: Mutex<Option<objc2::rc::Retained<NSRunningApplication>>> = Mutex::new(None);

fn get_data_dir() -> PathBuf {
    let data_dir = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("recall");
    fs::create_dir_all(&data_dir).ok();
    data_dir
}

fn get_history_path() -> PathBuf {
    get_data_dir().join("clipboard_history.jsonl")
}

fn save_entry(entry: &ClipboardEntry) -> std::io::Result<()> {
    let mut history = load_history();

    // Check if the same content exists and preserve its pinned state
    let existing_pinned = history
        .iter()
        .find(|e| e.content == entry.content)
        .map(|e| e.pinned)
        .unwrap_or(false);

    history.retain(|e| e.content != entry.content);

    history.push(ClipboardEntry {
        timestamp: entry.timestamp,
        content: entry.content.clone(),
        pinned: existing_pinned,
    });

    // Trim history while preserving pinned items
    if history.len() > MAX_HISTORY_ENTRIES {
        // Separate pinned and unpinned items
        let pinned: Vec<_> = history.iter().filter(|e| e.pinned).cloned().collect();
        let mut unpinned: Vec<_> = history.iter().filter(|e| !e.pinned).cloned().collect();

        // Calculate how many unpinned items we can keep
        let unpinned_limit = MAX_HISTORY_ENTRIES.saturating_sub(pinned.len());

        // Keep only the newest unpinned items
        if unpinned.len() > unpinned_limit {
            let start = unpinned.len() - unpinned_limit;
            unpinned = unpinned.split_off(start);
        }

        // Rebuild history: unpinned first (older), then pinned
        history = unpinned;
        history.extend(pinned);

        // Sort by timestamp to maintain chronological order
        history.sort_by_key(|a| a.timestamp);
    }

    limit_unpinned_bytes(&mut history);

    save_history(&history)
}

/// Drops unpinned entries until their text fits in MAX_UNPINNED_BYTES.
/// The largest entries go first (the older one on a tie), so that a few large
/// copies cannot push out the many small ones. The newest unpinned entry stays,
/// unless it is over MAX_ENTRY_BYTES (written by a version without that limit).
fn limit_unpinned_bytes(history: &mut Vec<ClipboardEntry>) {
    let mut total: usize = history
        .iter()
        .filter(|e| !e.pinned)
        .map(|e| e.content.len())
        .sum();
    if total <= MAX_UNPINNED_BYTES {
        return;
    }

    let newest = history.iter().rposition(|e| !e.pinned);
    let mut candidates: Vec<(usize, usize)> = history
        .iter()
        .enumerate()
        .filter(|(i, e)| !e.pinned && (Some(*i) != newest || e.content.len() > MAX_ENTRY_BYTES))
        .map(|(i, e)| (i, e.content.len()))
        .collect();
    // The sort is stable, so entries of the same size stay oldest first
    candidates.sort_by_key(|&(_, size)| std::cmp::Reverse(size));

    let mut keep = vec![true; history.len()];
    for (i, size) in candidates {
        if total <= MAX_UNPINNED_BYTES {
            break;
        }
        keep[i] = false;
        total -= size;
    }

    let mut keep = keep.into_iter();
    history.retain(|_| keep.next().unwrap_or(true));
}

fn save_history(history: &[ClipboardEntry]) -> std::io::Result<()> {
    write_history(&get_history_path(), history)
}

/// Replaces the history file in one step: writes a temporary file beside it and
/// renames that over it, so that a failed write (for example on a full disk)
/// leaves the saved history as it was.
fn write_history(path: &Path, history: &[ClipboardEntry]) -> std::io::Result<()> {
    let _guard = HISTORY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // If the history file is a symlink, replace the file it points to, not the link
    let target = fs::canonicalize(path)
        .or_else(|_| fs::read_link(path).map(|link| path.with_file_name(link)))
        .unwrap_or_else(|_| path.to_path_buf());

    // Opened for writing so that a read-only history file is still an error
    let permissions = match OpenOptions::new().write(true).open(&target) {
        Ok(current) => Some(current.metadata()?.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    let temp = target.with_extension("jsonl.tmp");
    let result =
        write_temp_history(&temp, permissions, history).and_then(|_| fs::rename(&temp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Writes the temporary file of write_history. The permissions of the current
/// history file are set before any clipboard text is in the new one.
fn write_temp_history(
    temp: &Path,
    permissions: Option<fs::Permissions>,
    history: &[ClipboardEntry],
) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(temp)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    for e in history {
        let json = serde_json::to_string(e)?;
        writeln!(file, "{}", json)?;
    }
    file.sync_all()
}

fn load_history() -> Vec<ClipboardEntry> {
    let path = get_history_path();
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let reader = BufReader::new(file);
    reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

#[tauri::command]
fn get_history() -> HistoryResponse {
    let mut history = load_history();
    // The file may come from a version without the size limit
    limit_unpinned_bytes(&mut history);
    history.reverse();
    HistoryResponse {
        entries: history,
        max_entries: MAX_HISTORY_ENTRIES,
    }
}

#[tauri::command]
fn copy_to_clipboard(content: String) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|e| e.to_string())?;
    clipboard.set_text(&content).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn toggle_pin(timestamp: String, pinned: bool) -> Result<(), String> {
    let mut history = load_history();

    // Find the entry by timestamp and update its pinned state
    if let Some(entry) = history
        .iter_mut()
        .find(|e| e.timestamp.to_rfc3339() == timestamp)
    {
        entry.pinned = pinned;
    } else {
        return Err("Entry not found".to_string());
    }

    save_history(&history).map_err(|e| e.to_string())
}

#[tauri::command]
fn clear_all_history() -> Result<(), String> {
    let history = load_history();
    let pinned: Vec<_> = history.into_iter().filter(|e| e.pinned).collect();

    if pinned.is_empty() {
        let path = get_history_path();
        if path.exists() {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
    } else {
        save_history(&pinned).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn restore_previous_app() -> Result<(), String> {
    let previous_app = PREVIOUS_APP.lock().unwrap().clone();
    if let Some(app) = previous_app {
        // Use empty options set - the default behavior will activate the app
        app.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn restore_previous_app() -> Result<(), String> {
    Ok(())
}

fn start_clipboard_monitor(app_handle: AppHandle, running: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut clipboard = match Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                log::error!("Failed to access clipboard: {}", e);
                return;
            }
        };
        let mut last_content: Option<String> = None;

        while running.load(Ordering::Relaxed) {
            if let Ok(current) = clipboard.get_text() {
                let is_new = match &last_content {
                    Some(last) => last != &current,
                    None => true,
                };

                if current.len() > MAX_ENTRY_BYTES {
                    // Not stored, and not kept in memory either. Forgetting the last
                    // text means that copying it again after this counts as new.
                    last_content = None;
                } else if is_new && !current.is_empty() {
                    let entry = ClipboardEntry {
                        timestamp: Local::now(),
                        content: current.clone(),
                        pinned: false,
                    };

                    if let Err(e) = save_entry(&entry) {
                        log::error!("保存エラー: {}", e);
                    } else {
                        let _ = app_handle.emit("clipboard-changed", &entry);
                    }

                    last_content = Some(current);
                }
            }

            thread::sleep(Duration::from_millis(500));
        }
    });
}

fn show_window_at_mouse(app_handle: &AppHandle) {
    if let Some(window) = app_handle.get_webview_window("main") {
        // Capture the currently active application before showing our window
        #[cfg(target_os = "macos")]
        {
            let workspace = NSWorkspace::sharedWorkspace();
            if let Some(active_app) = workspace.frontmostApplication() {
                // Only store if it's not our own app
                let bundle_id = active_app.bundleIdentifier();
                if let Some(id) = bundle_id {
                    let id_str = id.to_string();
                    if id_str != "com.recall.clipboard" {
                        *PREVIOUS_APP.lock().unwrap() = Some(active_app.clone());
                    }
                }
            }
        }

        // Only hide if already visible (to trigger re-show)
        // Skip hide on initial show to prevent flicker
        let is_visible = window.is_visible().unwrap_or(false);
        if is_visible {
            let _ = window.hide();
        }

        // Get the current mouse position using CGEvent (macOS)
        // CGEvent returns coordinates in the global display coordinate system (top-left origin)
        // which works correctly with multiple monitors
        #[cfg(target_os = "macos")]
        {
            use core_graphics::display::CGDisplay;
            use core_graphics::event::CGEvent;
            use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

            if let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) {
                let event = CGEvent::new(source);
                if let Ok(event) = event {
                    let location = event.location();
                    let mouse_x = location.x as i32;
                    let mouse_y = location.y as i32;

                    // CGEvent / CGDisplay return coordinates in logical points,
                    // but window.outer_size() returns physical pixels. Convert
                    // window size to logical points so all calculations share units.
                    let scale_factor = window.scale_factor().unwrap_or(1.0);
                    let (window_width, window_height) = if let Ok(size) = window.outer_size() {
                        (
                            (size.width as f64 / scale_factor) as i32,
                            (size.height as f64 / scale_factor) as i32,
                        )
                    } else {
                        (500, 600) // fallback
                    };

                    // Find the display containing the mouse cursor
                    let (screen_x, screen_y, screen_width, screen_height) = {
                        let mut found_bounds = None;

                        // Get all active displays and find the one containing the mouse
                        if let Ok(display_ids) = CGDisplay::active_displays() {
                            for display_id in display_ids {
                                let display = CGDisplay::new(display_id);
                                let bounds = display.bounds();
                                let x = bounds.origin.x;
                                let y = bounds.origin.y;
                                let w = bounds.size.width;
                                let h = bounds.size.height;

                                // Check if mouse is within this display
                                if location.x >= x
                                    && location.x < x + w
                                    && location.y >= y
                                    && location.y < y + h
                                {
                                    found_bounds = Some((x as i32, y as i32, w as i32, h as i32));
                                    break;
                                }
                            }
                        }

                        // Fallback to main display if not found
                        found_bounds.unwrap_or_else(|| {
                            let main = CGDisplay::main();
                            let bounds = main.bounds();
                            (
                                bounds.origin.x as i32,
                                bounds.origin.y as i32,
                                bounds.size.width as i32,
                                bounds.size.height as i32,
                            )
                        })
                    };

                    // Calculate initial position (centered horizontally on cursor, slightly below)
                    let mut new_x = mouse_x - window_width / 2;
                    let mut new_y = mouse_y + 10;

                    // Clamp to screen bounds with margins
                    let menu_bar_height = 25;
                    let edge_margin = 10; // margin from screen edges
                    let screen_left = screen_x + edge_margin;
                    let screen_right = screen_x + screen_width - window_width - edge_margin;
                    let screen_top = screen_y + menu_bar_height + edge_margin;
                    let screen_bottom = screen_y + screen_height - window_height - edge_margin;

                    // Clamp X position
                    if new_x < screen_left {
                        new_x = screen_left;
                    } else if new_x > screen_right {
                        new_x = screen_right;
                    }

                    // Clamp Y position
                    if new_y < screen_top {
                        new_y = screen_top;
                    } else if new_y > screen_bottom {
                        // If window would go below screen, show it above the cursor instead
                        new_y = mouse_y - window_height - 10;
                        if new_y < screen_top {
                            new_y = screen_top;
                        }
                    }

                    let _ = window.set_position(LogicalPosition::new(new_x as f64, new_y as f64));
                }
            }
        }

        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[cfg(target_os = "macos")]
fn start_hotkey_listener(app_handle: AppHandle) {
    use std::sync::Mutex;

    println!("[Recall] Starting hotkey listener with NSEvent...");

    // Use static variables wrapped in Mutex for thread safety
    static LAST_OPTION_RELEASE: Mutex<Option<Instant>> = Mutex::new(None);
    static LAST_TRIGGER: Mutex<Option<Instant>> = Mutex::new(None);
    static OPTION_WAS_PRESSED: Mutex<bool> = Mutex::new(false);

    // Store app_handle in a thread-safe way
    static APP_HANDLE: Mutex<Option<AppHandle>> = Mutex::new(None);
    *APP_HANDLE.lock().unwrap() = Some(app_handle);

    // Run on separate thread since NSRunLoop blocks
    thread::spawn(move || {
        // Global monitor for when other apps are focused
        let global_block = StackBlock::new(|event: NonNull<NSEvent>| {
            let event = unsafe { event.as_ref() };
            let modifier_flags = event.modifierFlags();
            let option_pressed = modifier_flags.contains(NSEventModifierFlags::Option);

            let mut was_pressed = OPTION_WAS_PRESSED.lock().unwrap();
            let mut last_release = LAST_OPTION_RELEASE.lock().unwrap();
            let mut last_trigger = LAST_TRIGGER.lock().unwrap();

            if option_pressed {
                *was_pressed = true;
            } else if *was_pressed {
                *was_pressed = false;
                let now = Instant::now();

                if let Some(last) = *last_release {
                    let elapsed = now.duration_since(last).as_millis();
                    if elapsed < DOUBLE_TAP_THRESHOLD_MS {
                        println!("[Recall] Option double tap detected!");
                        if let Some(ref handle) = *APP_HANDLE.lock().unwrap() {
                            let _ = handle.emit("show-window-at-mouse", ());
                        }
                        *last_release = None;
                        *last_trigger = Some(now);
                        return;
                    }
                }
                *last_release = Some(now);
            }
        });

        let _ = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
            NSEventMask::FlagsChanged,
            &global_block,
        );

        // Local monitor for when our app is focused
        let local_block = StackBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
            let event_ref = unsafe { event.as_ref() };
            let modifier_flags = event_ref.modifierFlags();
            let option_pressed = modifier_flags.contains(NSEventModifierFlags::Option);

            let mut was_pressed = OPTION_WAS_PRESSED.lock().unwrap();
            let mut last_release = LAST_OPTION_RELEASE.lock().unwrap();
            let mut last_trigger = LAST_TRIGGER.lock().unwrap();

            if option_pressed {
                *was_pressed = true;
            } else if *was_pressed {
                *was_pressed = false;
                let now = Instant::now();

                if let Some(last) = *last_release {
                    let elapsed = now.duration_since(last).as_millis();
                    if elapsed < DOUBLE_TAP_THRESHOLD_MS {
                        println!("[Recall] Option double tap detected (local)!");
                        if let Some(ref handle) = *APP_HANDLE.lock().unwrap() {
                            let _ = handle.emit("show-window-at-mouse", ());
                        }
                        *last_release = None;
                        *last_trigger = Some(now);
                    }
                } else {
                    *last_release = Some(now);
                }
            }
            // Return the event as-is
            event.as_ptr()
        });

        // Safety: NSEvent::addLocalMonitorForEventsMatchingMask_handler requires unsafe
        // because it returns a nullable pointer
        unsafe {
            let _ = NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::FlagsChanged,
                &local_block,
            );
        }

        println!("[Recall] NSEvent global and local monitors registered");

        // Keep the thread alive and run the event loop
        let run_loop = NSRunLoop::currentRunLoop();
        run_loop.run();
    });
}

#[cfg(not(target_os = "macos"))]
fn start_hotkey_listener(_app_handle: AppHandle) {
    // No-op on non-macOS platforms
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {
            // Don't show window on second instance launch
            // Window should only be shown via Option key double-tap
        }))
        .plugin(tauri_plugin_shell::init())
        .invoke_handler(tauri::generate_handler![
            get_history,
            copy_to_clipboard,
            toggle_pin,
            clear_all_history,
            restore_previous_app
        ])
        .setup(move |app| {
            // Start clipboard monitoring
            start_clipboard_monitor(app.handle().clone(), running_clone.clone());

            // Start hotkey listener for Option key double-tap
            start_hotkey_listener(app.handle().clone());

            // Listen for show-window-at-mouse event from hotkey listener
            let app_handle = app.handle().clone();
            app.listen("show-window-at-mouse", move |_| {
                show_window_at_mouse(&app_handle);
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    // Hide window instead of closing
                    let _ = window.hide();
                    api.prevent_close();
                }
                tauri::WindowEvent::Focused(false) => {
                    // Hide window when it loses focus (Spotlight-like behavior)
                    let _ = window.hide();
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Reopen { .. } = event {
                // Dock icon clicked
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.center();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes an entry of `size` bytes: the label, filled up with dashes.
    fn entry(label: &str, size: usize, pinned: bool) -> ClipboardEntry {
        ClipboardEntry {
            timestamp: Local::now(),
            content: label.to_string() + &"-".repeat(size - label.len()),
            pinned,
        }
    }

    /// Returns the labels that were given to entry(), in history order.
    fn labels(history: &[ClipboardEntry]) -> Vec<&str> {
        history
            .iter()
            .map(|e| e.content.trim_end_matches('-'))
            .collect()
    }

    #[test]
    fn large_copies_do_not_push_out_small_or_pinned_entries() {
        let mut history = vec![
            entry("small", 100, false),
            entry("pinned", 2 * 1024 * 1024, true),
            entry("medium", 47_000, false),
        ];
        for i in 0..12 {
            history.push(entry(&format!("big{i}"), 1024 * 1024, false));
            limit_unpinned_bytes(&mut history);
        }

        assert_eq!(
            labels(&history),
            [
                "small", "pinned", "medium", "big3", "big4", "big5", "big6", "big7", "big8",
                "big9", "big10", "big11"
            ]
        );
    }

    #[test]
    fn newest_entry_is_kept_even_when_it_is_the_largest() {
        let mut history: Vec<_> = (0..20)
            .map(|i| entry(&format!("old{i}"), 512 * 1024, false))
            .collect();
        history.push(entry("new", 1024 * 1024, false));

        limit_unpinned_bytes(&mut history);

        assert_eq!(history.len(), 19);
        assert_eq!(labels(&history)[0], "old2");
        assert_eq!(labels(&history)[18], "new");
    }

    #[test]
    fn oversized_newest_entry_from_an_older_version_is_dropped() {
        let mut history = vec![
            entry("small", 100, false),
            entry("huge", 11 * 1024 * 1024, false),
        ];

        limit_unpinned_bytes(&mut history);

        assert_eq!(labels(&history), ["small"]);
    }

    /// Makes an empty folder for one test, so that no test touches the real history.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("recall-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn failed_write_leaves_the_saved_history_as_it_was() {
        let dir = test_dir("failed-write");
        let path = dir.join("clipboard_history.jsonl");
        fs::write(&path, "saved\n").unwrap();
        // A folder in the place of the temporary file makes the write fail
        fs::create_dir(dir.join("clipboard_history.jsonl.tmp")).unwrap();

        assert!(write_history(&path, &[entry("new", 10, false)]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "saved\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_replaces_the_linked_file_and_keeps_its_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = test_dir("linked-write");
        let file = dir.join("real.jsonl");
        let link = dir.join("clipboard_history.jsonl");
        fs::write(&file, "saved\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        symlink("real.jsonl", &link).unwrap();

        write_history(&link, &[entry("new", 10, false)]).unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(fs::read_to_string(&file).unwrap().contains("new-------"));
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        fs::remove_dir_all(&dir).unwrap();
    }
}
