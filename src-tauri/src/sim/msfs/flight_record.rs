//! `--flight-record PATH`: writes what MSFS says around a take-off and a
//! landing to a file, to find out which variables each aircraft fills.
//! A SimConnect connection of its own, so it runs next to the tray app; it
//! only reads, and nothing goes to SkyNexus. What it asks for and the format
//! of the file are in [`crate::sim::flight_vars`].

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;

use super::flight_feed::{End, Event, Feed};
use super::*;
use crate::flight::recorder::Pace;
use crate::flight::vars::built_in;
use crate::sim::flight_vars::{frame_line, header, near_runway, number, VARS};

const POLL: Duration = Duration::from_millis(5);
const RETRY: Duration = Duration::from_secs(3);

/// Records until `stop`, or until MSFS closes after it was there.
pub fn run(path: &Path, stop: &AtomicBool) -> anyhow::Result<()> {
    let (file, path) = create(path)?;
    let mut out = Out {
        file: BufWriter::new(file),
        started: Instant::now(),
        frames: 0,
    };
    let started = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    out.write(&header(&started))?;
    out.file.flush()?;
    println!("Recording to {}", path.display());
    println!("Waiting for MSFS...");
    let mut said = String::new();
    while !stop.load(Ordering::SeqCst) {
        match Feed::connect("SkyNexus flight recording", built_in()) {
            Ok(mut feed) => {
                println!("Connected to MSFS.");
                match record(&mut feed, &mut out, stop)? {
                    None => break,
                    Some(End::Quit) => {
                        println!("MSFS has closed.");
                        break;
                    }
                    // A connection opened while MSFS starts can stay mute.
                    Some(End::Silent) => println!("No answer from MSFS; connecting again."),
                }
            }
            Err(e) => {
                let e = e.to_string();
                if e != said {
                    println!("MSFS: {e}");
                    said = e;
                }
            }
        }
        let until = Instant::now() + RETRY;
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    out.write("# end\n")?;
    out.file.flush()?;
    println!("Done. {} frames in {}", out.frames, path.display());
    Ok(())
}

/// Never writes over a file. In a folder it makes a name of its own.
fn create(path: &Path) -> anyhow::Result<(File, PathBuf)> {
    let path = if path.is_dir() {
        path.join(
            chrono::Local::now()
                .format("skynexus-meting-%Y%m%d-%H%M%S.txt")
                .to_string(),
        )
    } else {
        path.to_path_buf()
    };
    let file = File::create_new(&path).with_context(|| format!("cannot create {}", path.display()))?;
    Ok((file, path))
}

struct Out {
    file: BufWriter<File>,
    started: Instant,
    frames: u64,
}

impl Out {
    fn write(&mut self, s: &str) -> anyhow::Result<()> {
        self.file.write_all(s.as_bytes()).context("cannot write the recording")
    }

    fn ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }
}

/// Writes what the feed hands on, until MSFS goes away or `stop`.
fn record(feed: &mut Feed, out: &mut Out, stop: &AtomicBool) -> anyhow::Result<Option<End>> {
    feed.set_pace(Pace::Frame);
    let mut next_flush = Instant::now() + Duration::from_secs(1);
    let mut told_short = false;
    let mut writing = false;
    while !stop.load(Ordering::SeqCst) {
        let mut written = Ok(());
        let ended = feed.poll(&mut |event| {
            if written.is_ok() {
                written = write_event(out, event, &mut told_short, &mut writing);
            }
        });
        written?;
        if let Err(end) = ended {
            return Ok(Some(end));
        }
        if Instant::now() >= next_flush {
            out.file.flush().context("cannot write the recording")?;
            next_flush = Instant::now() + Duration::from_secs(1);
        }
        std::thread::sleep(POLL);
    }
    Ok(None)
}

fn write_event(out: &mut Out, event: Event<'_>, told_short: &mut bool, writing: &mut bool) -> anyhow::Result<()> {
    let ms = out.ms();
    match event {
        Event::Refused(code, _, name) => out.write(&format!("X\t{ms}\t{code}\t{name}\n"))?,
        Event::Flying(flying) => {
            out.write(&format!("S\t{ms}\t{}\n", u8::from(flying)))?;
            println!("{}", if flying { "In a flight." } else { "No flight loaded." });
        }
        Event::Frame(row) => {
            let near = near_runway(&row);
            if near {
                out.write(&frame_line(ms, &row))?;
                out.frames += 1;
            }
            if near != *writing {
                *writing = near;
                println!(
                    "{}",
                    if near {
                        "Near a runway: writing every frame."
                    } else {
                        "Clear of the runway."
                    }
                );
            }
        }
        Event::ShortFrame(bytes) => {
            if !std::mem::replace(told_short, true) {
                out.write(&format!("# frame block of {bytes} bytes\n"))?;
            }
        }
        Event::Title(title) => {
            let title = title.replace(['\t', '\n', '\r'], " ");
            println!("Aircraft: {title}");
            out.write(&format!("A\t{ms}\t{title}\n"))?;
        }
        Event::Var(i, v) => {
            if let Some(var) = VARS.get(i) {
                out.write(&format!("V\t{ms}\t{}\t{}\n", var.name, number(v)))?;
            }
        }
    }
    Ok(())
}
