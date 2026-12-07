//! A record of where windows were, kept on disk.
//!
//! A window handle does not outlive its window, so a window is remembered by the executable,
//! class and title that the workspace rules also go by, together with the monitor (by its device
//! id), the workspace and the position in the workspace that it was in. The record is written a
//! moment after the arrangement last changed, so it is there after a crash too.

use crate::DATA_DIR;
use crate::window::Window;

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// How long the arrangement has to stay as it is before it is written down
const DEBOUNCE: Duration = Duration::from_secs(1);

/// The longest that the record is held back while the arrangement keeps changing
const MAX_WAIT: Duration = Duration::from_secs(5);

/// The most windows that are remembered, the ones that are closed included
const CAPACITY: usize = 256;

/// Whether the record of the last session has been dealt with. Until it has, what is on screen is
/// not an arrangement worth remembering
static STARTED: AtomicBool = AtomicBool::new(false);

/// The remembered windows that are not open, kept to be restored when they are opened again
static CLOSED: Mutex<Vec<RememberedWindow>> = Mutex::new(Vec::new());

/// The arrangement that was last asked to be written down
static LAST: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

static SAVER: OnceLock<Sender<Vec<Slot>>> = OnceLock::new();

/// Where a window is in the arrangement
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub hwnd: isize,
    /// The device id of the monitor, which is stable where the index of the monitor is not
    pub device_id: String,
    pub workspace_idx: usize,
    /// The index of the container, or of the window among the floating windows
    pub container_idx: usize,
    /// The index of the window in its container
    pub stack_idx: usize,
    pub floating: bool,
}

/// What a window is, as far as being recognised again goes
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub hwnd: isize,
    pub exe: String,
    pub class: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedWindow {
    pub exe: String,
    pub class: String,
    pub title: String,
    #[serde(flatten)]
    pub slot: Slot,
}

fn record_path() -> PathBuf {
    DATA_DIR.join("komorebi.window-positions.json")
}

pub fn parse(contents: &str) -> Vec<RememberedWindow> {
    serde_json::from_str(contents).unwrap_or_default()
}

/// Read the record of the last session, and keep what it holds until the windows are found
pub fn load() -> Vec<RememberedWindow> {
    match std::fs::read_to_string(record_path()) {
        Ok(contents) => parse(&contents),
        Err(_) => Vec::new(),
    }
}

/// Keep the remembered windows that are not open, and start remembering the arrangement
pub fn start(closed: Vec<RememberedWindow>) {
    // started once: turning the setting on while komorebi runs finds it started already
    if !STARTED.swap(true, Ordering::SeqCst) {
        *CLOSED.lock() = closed;
    }
}

/// Take the closed window that this window is out of what is remembered, if there is one
pub fn take_closed(window: &Identity) -> Option<RememberedWindow> {
    let mut closed = CLOSED.lock();
    let found = assign(&closed, std::slice::from_ref(window))[0]?;
    Some(closed.remove(found))
}

/// Remember a closed window again
pub fn keep_closed(window: RememberedWindow) {
    CLOSED.lock().insert(0, window);
}

/// Of the remembered windows, the one each open window is, if any
///
/// A window handle that is still there (komorebi was restarted, the window was not) is the surest
/// match, then the same title, then the same application. Each remembered window is given to one
/// open window at most, and the surest matches are given out first.
pub fn assign(remembered: &[RememberedWindow], open: &[Identity]) -> Vec<Option<usize>> {
    let mut assigned: Vec<Option<usize>> = vec![None; open.len()];
    let mut claimed = vec![false; remembered.len()];

    // 0: the same window handle, 1: the same title, 2: the same application
    let matches = |pass: usize, r: &RememberedWindow, o: &Identity| {
        r.exe == o.exe
            && r.class == o.class
            && match pass {
                0 => r.slot.hwnd == o.hwnd,
                1 => r.title == o.title,
                _ => true,
            }
    };

    for pass in 0..3 {
        for (idx, window) in open.iter().enumerate() {
            if assigned[idx].is_some() {
                continue;
            }

            if let Some(found) = remembered
                .iter()
                .enumerate()
                .position(|(r_idx, r)| !claimed[r_idx] && matches(pass, r, window))
            {
                claimed[found] = true;
                assigned[idx] = Some(found);
            }
        }
    }

    assigned
}

/// The index of the monitor with this device id, if it is connected
pub fn monitor_idx(device_id: &str, connected: &[&str]) -> Option<usize> {
    connected.iter().position(|id| *id == device_id)
}

/// The remembered windows that are in the way of one another, sorted so that a window is placed
/// after the ones that come before it in its workspace
pub fn placement_order(slots: &mut [(usize, usize, usize, usize)]) {
    slots.sort();
}

/// What to write down: the open windows, then the remembered windows that are not open, as many
/// as there is room for. The closed windows that an open window is are dropped for good.
pub fn merge(
    open: Vec<RememberedWindow>,
    closed: &mut Vec<RememberedWindow>,
    capacity: usize,
) -> Vec<RememberedWindow> {
    closed.retain(|c| {
        !open.iter().any(|o| {
            o.exe == c.exe
                && o.class == c.class
                && (o.slot.hwnd == c.slot.hwnd || o.title == c.title)
        })
    });
    closed.truncate(capacity.saturating_sub(open.len()));

    let mut all = open;
    all.extend(closed.iter().cloned());
    all
}

fn identity(hwnd: isize) -> Option<(String, String, String)> {
    let window = Window::from(hwnd);
    Some((
        window.exe().ok()?,
        window.class().ok()?,
        window.title().ok()?,
    ))
}

/// Ask for the arrangement to be written down once it has stopped changing
pub fn remember(slots: Vec<Slot>) {
    if cfg!(test) || !STARTED.load(Ordering::SeqCst) {
        return;
    }

    // events that leave the arrangement as it was are not worth a write
    {
        let mut last = LAST.lock();
        if *last == slots {
            return;
        }
        last.clone_from(&slots);
    }

    let sender = SAVER.get_or_init(|| {
        let (sender, receiver) = crossbeam_channel::unbounded::<Vec<Slot>>();

        std::thread::spawn(move || {
            while let Ok(mut latest) = receiver.recv() {
                // a stream of changes does not hold the record back for longer than this
                let first = Instant::now();
                while first.elapsed() < MAX_WAIT {
                    match receiver.recv_timeout(DEBOUNCE) {
                        Ok(newer) => latest = newer,
                        Err(_) => break,
                    }
                }

                if let Err(error) = write(&latest) {
                    tracing::error!("could not record the window positions: {error}");
                }
            }
        });

        sender
    });

    let _ = sender.send(slots);
}

fn write(slots: &[Slot]) -> std::io::Result<()> {
    let open = slots
        .iter()
        .filter_map(|slot| {
            let (exe, class, title) = identity(slot.hwnd)?;
            Some(RememberedWindow {
                exe,
                class,
                title,
                slot: slot.clone(),
            })
        })
        .collect();

    let all = merge(open, &mut CLOSED.lock(), CAPACITY);
    let json = serde_json::to_string_pretty(&all).map_err(std::io::Error::other)?;

    // written next to the record and moved over it, so that a crash does not leave half of it
    let path = record_path();
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json)?;
    std::fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remembered(hwnd: isize, exe: &str, class: &str, title: &str) -> RememberedWindow {
        RememberedWindow {
            exe: exe.to_string(),
            class: class.to_string(),
            title: title.to_string(),
            slot: Slot {
                hwnd,
                device_id: "MON1".to_string(),
                workspace_idx: 1,
                container_idx: 2,
                stack_idx: 0,
                floating: false,
            },
        }
    }

    fn open(hwnd: isize, exe: &str, class: &str, title: &str) -> Identity {
        Identity {
            hwnd,
            exe: exe.to_string(),
            class: class.to_string(),
            title: title.to_string(),
        }
    }

    #[test]
    fn round_trips_through_json() {
        let windows = vec![
            remembered(1, "a.exe", "A", "one"),
            remembered(2, "b.exe", "B", ""),
        ];
        let json = serde_json::to_string_pretty(&windows).unwrap();
        assert_eq!(parse(&json), windows);
    }

    #[test]
    fn a_record_that_is_not_readable_is_empty() {
        assert!(parse("").is_empty());
        assert!(parse("{ not json").is_empty());
        assert!(parse(r#"[{"exe": "a.exe"}]"#).is_empty());
    }

    #[test]
    fn the_same_handle_is_the_surest_match() {
        let remembered = vec![
            remembered(10, "a.exe", "A", "same title"),
            remembered(20, "a.exe", "A", "same title"),
        ];
        let open = vec![open(20, "a.exe", "A", "same title")];
        assert_eq!(assign(&remembered, &open), vec![Some(1)]);
    }

    #[test]
    fn a_handle_of_another_application_is_not_a_match() {
        let remembered = vec![remembered(10, "a.exe", "A", "one")];
        let open = vec![open(10, "b.exe", "B", "one")];
        assert_eq!(assign(&remembered, &open), vec![None]);
    }

    #[test]
    fn the_same_title_wins_over_the_same_application() {
        let remembered = vec![
            remembered(1, "a.exe", "A", "first"),
            remembered(2, "a.exe", "A", "second"),
        ];
        let open = vec![open(7, "a.exe", "A", "second")];
        assert_eq!(assign(&remembered, &open), vec![Some(1)]);
    }

    #[test]
    fn a_changed_title_is_still_the_same_application() {
        let remembered = vec![remembered(1, "a.exe", "A", "old title")];
        let open = vec![open(7, "a.exe", "A", "new title")];
        assert_eq!(assign(&remembered, &open), vec![Some(0)]);
    }

    #[test]
    fn a_remembered_window_is_given_to_one_open_window() {
        let remembered = vec![remembered(1, "a.exe", "A", "one")];
        let open = vec![open(7, "a.exe", "A", "one"), open(8, "a.exe", "A", "one")];
        assert_eq!(assign(&remembered, &open), vec![Some(0), None]);
    }

    #[test]
    fn the_surest_match_is_given_out_first() {
        // the window that is first in line takes the remembered window with its title, not
        // the one that is only the same application
        let remembered = vec![
            remembered(1, "a.exe", "A", "other"),
            remembered(2, "a.exe", "A", "mine"),
        ];
        let open = vec![open(7, "a.exe", "A", "mine")];
        assert_eq!(assign(&remembered, &open), vec![Some(1)]);
    }

    #[test]
    fn windows_that_were_not_remembered_are_not_assigned() {
        let remembered = vec![remembered(1, "a.exe", "A", "one")];
        let open = vec![open(7, "c.exe", "C", "three")];
        assert_eq!(assign(&remembered, &open), vec![None]);
    }

    #[test]
    fn finds_a_monitor_by_device_id() {
        let connected = ["MON1", "MON2"];
        assert_eq!(monitor_idx("MON2", &connected), Some(1));
        assert_eq!(monitor_idx("MON3", &connected), None);
    }

    #[test]
    fn placement_goes_in_the_order_of_the_layout() {
        let mut slots = vec![(1, 0, 2, 0), (0, 1, 0, 1), (0, 1, 0, 0), (0, 0, 5, 0)];
        placement_order(&mut slots);
        assert_eq!(
            slots,
            vec![(0, 0, 5, 0), (0, 1, 0, 0), (0, 1, 0, 1), (1, 0, 2, 0)]
        );
    }

    #[test]
    fn closed_windows_are_kept_until_they_are_open_again() {
        let open_now = vec![remembered(1, "a.exe", "A", "one")];
        let mut closed = vec![
            remembered(2, "b.exe", "B", "gone"),
            remembered(3, "a.exe", "A", "one"),
        ];

        let all = merge(open_now, &mut closed, 10);

        assert_eq!(all.len(), 2);
        assert_eq!(all[1].exe, "b.exe");
        assert_eq!(closed.len(), 1);
    }

    #[test]
    fn closed_windows_are_dropped_to_stay_within_capacity() {
        let open_now = vec![remembered(1, "a.exe", "A", "one")];
        let mut closed = vec![
            remembered(2, "b.exe", "B", "first"),
            remembered(3, "c.exe", "C", "second"),
        ];

        let all = merge(open_now, &mut closed, 2);

        assert_eq!(all.len(), 2);
        assert_eq!(all[1].exe, "b.exe");
    }
}
