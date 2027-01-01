//! Where Hyprland has put this process's toplevels, which Wayland tells no
//! client, asked over Hyprland's own socket.

use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{Rect, Window};

/// How long a guest may be held up by a compositor that does not answer. One
/// that does takes well under a millisecond.
const TIMEOUT: Duration = Duration::from_millis(20);

/// The toplevels of this process that are on a workspace being shown, frontmost
/// first, each with its real rectangle in the compositor's layout. `None` if
/// that is not known for all of them.
///
/// Only on the video thread, which is the one that destroys toplevels.
// FIXME (ACCURACY): Hyprland rounds to integers, and during an animation
// answers with where the window is going.
pub fn toplevel_rects() -> Option<Vec<(Window, Rect)>> {
    if !crate::video::is_video_thread() || crate::pointer::scales_to_display() {
        return None;
    }
    let display = crate::video::wayland_display()?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let instance = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let socket = Path::new(&runtime)
        .join("hypr")
        .join(instance)
        .join(".socket.sock");

    let windows = crate::video::wayland_toplevels();
    let tagged = |wanted: &str| {
        let mut windows = windows.iter().map(|(window, _)| *window);
        windows.find(|window| tag(*window) == wanted)
    };
    let pid = std::process::id();
    parse(&request(&socket)?, pid, tagged).or_else(|| {
        // Showing a window makes a new toplevel, which has no tag yet.
        for (window, toplevel) in &windows {
            let tag = CString::new(tag(*window)).expect("a tag without NUL");
            crate::wayland::set_toplevel_tag(display, *toplevel, &tag);
        }
        // SAFETY: SDL's live display.
        unsafe { (crate::wayland_mask::client()?.flush)(display) };
        parse(&request(&socket)?, pid, tagged)
    })
}

/// Unique in this process. Title, class and size are not.
fn tag(window: Window) -> String {
    format!("rosemary-window-{}", crate::video::window_id(window))
}

/// Ask on a thread of its own, since connecting to a compositor that hangs can
/// wait without limit. Until it has answered, nothing more is asked.
fn request(socket: &Path) -> Option<String> {
    static ASKING: AtomicBool = AtomicBool::new(false);
    if ASKING.swap(true, Ordering::AcqRel) {
        return None;
    }
    let (answer, answered) = std::sync::mpsc::channel();
    let socket = PathBuf::from(socket);
    let asking = std::thread::Builder::new().spawn(move || {
        let reply = ask(&socket);
        ASKING.store(false, Ordering::Release);
        // Nobody listens any more if it came too late.
        let _ = answer.send(reply);
    });
    if asking.is_err() {
        ASKING.store(false, Ordering::Release);
    }
    answered.recv_timeout(TIMEOUT).ok()?.ok()
}

fn ask(socket: &Path) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(b"[[BATCH]]j/clients;j/monitors")?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply)?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

/// The shown windows of `pid` in a reply, frontmost first. `None` if `tagged`
/// does not know the tag of one, or if the reply is not laid out as Hyprland
/// does it: one field to a line, which no title can forge as its newlines are
/// escaped.
fn parse(
    reply: &str,
    pid: u32,
    tagged: impl Fn(&str) -> Option<Window>,
) -> Option<Vec<(Window, Rect)>> {
    let (clients, monitors) = reply.split_once("\n\n\n")?;
    let on_monitors = |kind| -> Option<Vec<&str>> {
        let mut shown = objects(monitors)?
            .map(|monitor| workspace(monitor, kind))
            .collect::<Option<Vec<_>>>()?;
        shown.retain(|address| !address.is_empty());
        Some(shown)
    };
    let active = on_monitors("activeWorkspace")?;
    let special = on_monitors("specialWorkspace")?;

    let mut found = Vec::new();
    for client in objects(clients)? {
        if field(client, "pid")? != pid.to_string() {
            continue;
        }
        let window = tagged(field(client, "xdgTag")?)?;
        let (x, y) = pair(client, "at")?;
        let (w, h) = pair(client, "size")?;
        let on = workspace(client, "workspace")?;
        let in_special = special.contains(&on);
        // Not "visible" behind another of its group or a full-screen window.
        if field(client, "visible")? == "true" && (in_special || active.contains(&on)) {
            let layer = (in_special, field(client, "floating")? == "true");
            found.push((layer, (window, Rect { x, y, w, h })));
        }
    }
    // Hyprland lists its windows backmost first, but draws every floating one
    // over every tiled one, and a special workspace over both.
    found.reverse();
    found.sort_by_key(|(layer, _)| std::cmp::Reverse(*layer));
    Some(found.into_iter().map(|(_, window)| window).collect())
}

fn objects(list: &str) -> Option<std::str::Split<'_, &'static str>> {
    Some(list.strip_suffix("\n}]")?.split("\n}"))
}

fn field<'a>(object: &'a str, name: &str) -> Option<&'a str> {
    let (_, value) = object.split_once(&format!("\n    \"{name}\": "))?;
    Some(value.lines().next()?.trim_matches([',', '"', '[', ']']))
}

fn pair(object: &str, name: &str) -> Option<(i32, i32)> {
    let (a, b) = field(object, name)?.split_once(", ")?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn workspace<'a>(object: &'a str, name: &str) -> Option<&'a str> {
    field(object, &format!("{name}\": {{\n        \"address"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    const PID: u32 = 42;

    fn client(tag: usize, pid: i32, workspace: &str, more: &str) -> String {
        format!(
            r#"{{
    "address": "0x55d6097fdb30",
    {more},
    "at": [-10, 50],
    "size": [400, 500],
    "workspace": {{
        "address": "{workspace}",
        "type": "normal",
        "name": "{workspace}"
    }},
    "title": "\"}}],\n    \"pid\": 7,\n}}]\n\n\n\\",
    "pid": {pid},
    "xdgTag": "{tag}",
    "csd": false
}}"#
        )
    }

    fn reply(clients: &[String]) -> String {
        let monitors = r#"[{
    "id": 0,
    "activeWorkspace": {
        "address": "1",
        "id": 1,
        "name": "1"
    },
    "specialWorkspace": {
        "address": "",
        "name": ""
    },
    "reserved": [0, 0, 0, 0]
},{
    "id": 1,
    "activeWorkspace": {
        "address": "web"
    },
    "specialWorkspace": {
        "address": "special:notes"
    }
}]"#;
        format!("[{}]\n\n\n{monitors}", clients.join(","))
    }

    /// The tags of the shown windows, which here are the windows as well.
    fn shown(reply: &str) -> Option<Vec<usize>> {
        let windows = parse(reply, PID, |tag| Some(tag.parse::<usize>().ok()? as Window))?;
        let rect = Rect {
            x: -10,
            y: 50,
            w: 400,
            h: 500,
        };
        assert!(windows.iter().all(|(_, real)| *real == rect));
        Some(windows.iter().map(|(tag, _)| *tag as usize).collect())
    }

    const TILED: &str = "\"visible\": true,\n    \"floating\": false";
    const FLOATING: &str = "\"visible\": true,\n    \"floating\": true";
    const COVERED: &str = "\"visible\": false,\n    \"floating\": false";

    #[test]
    fn orders_the_shown_windows_of_this_process_front_to_back() {
        let clients = [
            client(1, 42, "special:notes", TILED),
            client(2, 42, "1", FLOATING),
            client(3, 42, "1", FLOATING),
            client(4, 42, "web", TILED),
            client(5, 42, "1", COVERED),
            client(6, 42, "elsewhere", TILED),
            client(7, 42, "", TILED),
            client(8, 7, "1", TILED),
            client(9, -1, "1", TILED),
        ];
        assert_eq!(shown(&reply(&clients)), Some(vec![1, 3, 2, 4]));
    }

    #[test]
    fn refuses_a_reply_that_is_cut_short_or_lacks_something() {
        let whole = reply(&[client(1, 42, "1", TILED)]);
        assert_eq!(shown(&whole), Some(vec![1]));
        for cut in 0..whole.len() {
            assert_eq!(shown(&whole[..cut]), None, "{}", &whole[..cut]);
        }
        assert_eq!(shown("unknown request"), None);
        assert_eq!(shown(&whole.replace("xdgTag", "other")), None);
        assert_eq!(
            shown(&whole.replace(r#""xdgTag": "1""#, r#""xdgTag": """#)),
            None
        );
    }

    #[test]
    fn gives_up_on_a_compositor_that_does_not_answer_and_asks_it_nothing_more() {
        let path = std::env::temp_dir().join(format!("rosemary-hypr-{}", std::process::id()));
        assert_eq!(request(&path), None, "no socket");
        let listener = UnixListener::bind(&path).unwrap();
        assert_eq!(request(&path), None, "no answer");
        assert_eq!(request(&path), None, "still none");
        let (asked, _) = listener.accept().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err(), "asked again");

        drop(asked);
        listener.set_nonblocking(false).unwrap();
        std::thread::spawn(move || {
            for asked in listener.incoming() {
                let mut asked = asked.unwrap();
                let _ = asked.read(&mut [0; 64]).unwrap();
                asked.write_all(b"reply").unwrap();
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while request(&path).as_deref() != Some("reply") {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        std::fs::remove_file(&path).unwrap();
    }
}
