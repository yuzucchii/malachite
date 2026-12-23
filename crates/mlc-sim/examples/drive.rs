//! Drives a simulator through the public [`Session`] alone, one command a line from stdin:
//! `boot`, `watch`, `follow`, `unwatch`, `shutdown`, `tap x y`, `drag x1 y1 x2 y2`, `swipe x1 y1 x2 y2`, `type text`,
//! `key usage`, `home`, `settle`, `save name`, `quit`. Coordinates are 0..=1 of the screen.
//!
//! `cargo run -p mlc-sim --example drive -- <udid> <folder for pictures>`
//!
//! It boots what it is told to: give it a simulator of your own.

#[cfg(target_os = "macos")]
fn main() {
    use std::io::BufRead as _;
    use std::time::{Duration, Instant};

    use mlc_sim::{Button, Command, DeviceState, Session, Status};

    let mut args = std::env::args().skip(1);
    let (Some(udid), Some(folder)) = (args.next(), args.next()) else {
        eprintln!("usage: drive <udid> <folder>");
        std::process::exit(2);
    };
    let session = Session::start();
    let state = session.state();
    let frames = session.frames();
    let began = Instant::now();
    let number = || frames.borrow().as_ref().map_or(0, |f| f.number);
    let until = |what: &str, limit: u64, done: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !done() {
            if start.elapsed() > Duration::from_secs(limit) {
                let s = state.borrow();
                println!("TIMEOUT {what}: status {:?} error {:?}", s.status, s.error);
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("{what}: {:.1} s", start.elapsed().as_secs_f32());
    };
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let (verb, rest) = line.split_once(' ').unwrap_or((&line, ""));
        let n: Vec<f32> = rest.split(' ').filter_map(|v| v.parse().ok()).collect();
        match (verb, n.as_slice()) {
            ("boot", _) => {
                session.send(Command::Boot(udid.clone()));
                until("booted", 200, &|| state.borrow().devices.iter().any(|d| d.udid == udid && d.state == DeviceState::Booted));
            }
            ("watch", _) => {
                let before = number();
                session.send(Command::Watch(Some(udid.clone())));
                until("live", 200, &|| state.borrow().status == Status::Live && number() > before);
            }
            // Without waiting: to watch a device and then boot it.
            ("follow", _) => session.send(Command::Watch(Some(udid.clone()))),
            ("unwatch", _) => session.send(Command::Watch(None)),
            ("shutdown", _) => {
                session.send(Command::Shutdown(udid.clone()));
                until("shut down", 90, &|| state.borrow().devices.iter().any(|d| d.udid == udid && d.state == DeviceState::Shutdown));
            }
            ("tap", &[x, y]) => {
                session.send(Command::Touch { x, y, down: true });
                std::thread::sleep(Duration::from_millis(80));
                session.send(Command::Touch { x, y, down: false });
            }
            // Moves at the pace of a hand and reports the pictures that came while the finger was still down.
            ("drag", &[x1, y1, x2, y2]) => {
                let before = number();
                for i in 0..=60 {
                    let t = i as f32 / 60.0;
                    session.send(Command::Touch { x: x1 + (x2 - x1) * t, y: y1 + (y2 - y1) * t, down: true });
                    std::thread::sleep(Duration::from_millis(16));
                }
                std::thread::sleep(Duration::from_millis(500));
                println!("pictures with the finger down: {}", number() - before);
                if let Some(f) = frames.borrow().as_ref() {
                    let _ = std::fs::write(format!("{folder}/held.jpg"), &f.jpeg).inspect_err(|e| println!("not saved: {e}"));
                }
                session.send(Command::Touch { x: x2, y: y2, down: false });
            }
            ("swipe", &[x1, y1, x2, y2]) => session.send(Command::Swipe { from: (x1, y1), to: (x2, y2), seconds: 0.25 }),
            ("type", _) => session.send(Command::Text(rest.into())),
            ("key", &[k]) => session.send(Command::Key(k as u64)),
            ("home", _) => session.send(Command::Press(Button::Home)),
            // Until no new picture has come for a second.
            ("settle", _) => {
                let start = Instant::now();
                let (mut last, mut since) = (number(), Instant::now());
                while since.elapsed() < Duration::from_secs(1) && start.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(20));
                    if number() != last {
                        (last, since) = (number(), Instant::now());
                    }
                }
            }
            ("save", _) => match frames.borrow().as_ref() {
                Some(f) => match std::fs::write(format!("{folder}/{rest}.jpg"), &f.jpeg) {
                    Ok(()) => println!("saved {rest}: picture {}, {} bytes", f.number, f.jpeg.len()),
                    Err(e) => println!("not saved: {e}"),
                },
                None => println!("no picture"),
            },
            ("quit", _) => break,
            _ => println!("not a command: {line}"),
        }
        let s = state.borrow();
        println!("[{:.1}] {line} -> {:?} screen {:?} picture {} error {:?}", began.elapsed().as_secs_f32(), s.status, s.screen_pt, number(), s.error);
    }
    drop(session);
    // Dropping does not block: give the session's thread the moment it needs to end its companion.
    std::thread::sleep(Duration::from_secs(3));
}

#[cfg(not(target_os = "macos"))]
fn main() {}
