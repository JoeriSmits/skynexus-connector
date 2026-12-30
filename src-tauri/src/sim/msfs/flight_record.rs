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

use super::*;
use crate::sim::flight_vars::{frame_line, frame_row, header, near_runway, number, FRAME_DATUMS, VARS};

const PERIOD_SIM_FRAME: u32 = 3;
const DEF_FRAME: u32 = 1;
const DEF_NAME: u32 = 2;
const REQ_FRAME: u32 = 1;
const REQ_NAME: u32 = 2;
const REQ_STATE: u32 = 3;
/// Definition and request of `VARS[i]` are this plus `i`.
const FIRST_VAR: u32 = 100;

const POLL: Duration = Duration::from_millis(5);
const RETRY: Duration = Duration::from_secs(3);
const STATE_EVERY: Duration = Duration::from_secs(2);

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
        match Recorder::connect() {
            Ok(mut rec) => {
                println!("Connected to MSFS.");
                match rec.record(&mut out, stop)? {
                    End::Stopped | End::Quit => break,
                    // A connection opened while MSFS starts can stay mute.
                    End::Silent => println!("No answer from MSFS; connecting again."),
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

enum End {
    Stopped,
    Quit,
    Silent,
}

struct Recorder {
    handle: Handle,
    api: Api,
    /// The packets that defined a variable, to name one that is refused.
    sent: Vec<(u32, &'static str)>,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // SAFETY: the handle came from SimConnect_Open and is closed once.
        unsafe {
            (self.api.close)(self.handle);
        }
    }
}

impl Recorder {
    fn connect() -> Result<Self, ConnectError> {
        let api = simconnect()?;
        let handle = open(&api, "SkyNexus flight recording")?;
        let mut rec = Recorder {
            handle,
            api,
            sent: Vec::new(),
        };
        for d in &FRAME_DATUMS {
            rec.define(DEF_FRAME, d);
        }
        rec.define(DEF_NAME, &TITLE_DATUMS[0]);
        for (i, d) in VARS.iter().enumerate() {
            rec.define(FIRST_VAR + i as u32, d);
        }
        rec.request_all();
        Ok(rec)
    }

    /// A refusal comes later, as an exception with the number of the packet.
    fn define(&mut self, def: u32, d: &Datum) {
        let hr = add_datum(&self.api, self.handle, def, d);
        let mut id = 0;
        // SAFETY: open handle and a valid out-pointer.
        let got = unsafe { (self.api.get_last_sent_packet_id)(self.handle, &mut id) };
        if hr == S_OK && got == S_OK {
            self.sent.push((id, d.name));
        }
    }

    /// Asking again replaces a request; needed for each flight loaded.
    fn request_all(&mut self) {
        self.request(REQ_FRAME, DEF_FRAME, PERIOD_SIM_FRAME, 0);
        self.request(REQ_NAME, DEF_NAME, PERIOD_SECOND, DATA_REQUEST_FLAG_CHANGED);
        for i in 0..VARS.len() as u32 {
            self.request(FIRST_VAR + i, FIRST_VAR + i, PERIOD_SECOND, DATA_REQUEST_FLAG_CHANGED);
        }
    }

    fn request(&mut self, req: u32, def: u32, period: u32, flags: u32) {
        // SAFETY: open handle, our own definition and request ids.
        unsafe {
            (self.api.request_data_on_sim_object)(self.handle, req, def, OBJECT_ID_USER, period, flags, 0, 0, 0);
        }
    }

    fn record(&mut self, out: &mut Out, stop: &AtomicBool) -> anyhow::Result<End> {
        let opened = Instant::now();
        let mut last_answer = opened;
        let mut next_state = opened;
        let mut next_flush = opened + Duration::from_secs(1);
        let mut flying: Option<bool> = None;
        let mut told_short = false;
        let mut writing = false;
        while !stop.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now >= next_state {
                let name = CString::new(SYSTEM_STATE_SIM).expect("no NUL");
                // SAFETY: open handle, a NUL-terminated name that outlives the call.
                unsafe { (self.api.request_system_state)(self.handle, REQ_STATE, name.as_ptr()) };
                next_state = now + STATE_EVERY;
            }
            loop {
                let mut data: *mut u8 = ptr::null_mut();
                let mut len: u32 = 0;
                // SAFETY: as in `MsfsSim::poll`: the buffer is used before the next call.
                let hr = unsafe { (self.api.get_next_dispatch)(self.handle, &mut data, &mut len) };
                if hr != S_OK || data.is_null() || len < 12 {
                    break;
                }
                // SAFETY: SimConnect reported `len` readable bytes at `data`.
                let msg = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
                let Some(head) = parse_header(msg) else { break };
                last_answer = Instant::now();
                let ms = out.ms();
                match head.id {
                    RECV_ID_QUIT => {
                        println!("MSFS has closed.");
                        return Ok(End::Quit);
                    }
                    RECV_ID_EXCEPTION => {
                        if let Some((code, packet, _)) = parse_exception(msg) {
                            let name = self.sent.iter().find(|s| s.0 == packet).map_or("?", |s| s.1);
                            out.write(&format!("X\t{ms}\t{code}\t{name}\n"))?;
                        }
                    }
                    RECV_ID_SYSTEM_STATE => {
                        if let Some((REQ_STATE, value)) = parse_system_state(msg) {
                            let now_flying = value == 1;
                            if flying != Some(now_flying) {
                                if now_flying && flying.is_some() {
                                    self.request_all();
                                }
                                flying = Some(now_flying);
                                out.write(&format!("S\t{ms}\t{}\n", u8::from(now_flying)))?;
                                println!(
                                    "{}",
                                    if now_flying {
                                        "In a flight."
                                    } else {
                                        "No flight loaded."
                                    }
                                );
                            }
                        }
                    }
                    RECV_ID_SIMOBJECT_DATA => {
                        let Some(od) = parse_object_data(msg) else { continue };
                        match od.request_id {
                            REQ_FRAME => match frame_row(od.data) {
                                Some(row) => {
                                    let near = near_runway(&row);
                                    if near {
                                        out.write(&frame_line(ms, &row))?;
                                        out.frames += 1;
                                    }
                                    if near != writing {
                                        writing = near;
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
                                None if !told_short => {
                                    told_short = true;
                                    out.write(&format!("# frame block of {} bytes\n", od.data.len()))?;
                                }
                                None => {}
                            },
                            REQ_NAME => {
                                if let Some(title) = decode_title(od.data) {
                                    let title = title.replace(['\t', '\n', '\r'], " ");
                                    println!("Aircraft: {title}");
                                    out.write(&format!("A\t{ms}\t{title}\n"))?;
                                }
                            }
                            req => {
                                let var = req.checked_sub(FIRST_VAR).and_then(|i| VARS.get(i as usize));
                                if let (Some(var), Some(v)) = (var, od.data.first_chunk::<8>()) {
                                    let v = number(f64::from_le_bytes(*v));
                                    out.write(&format!("V\t{ms}\t{}\t{v}\n", var.name))?;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if Instant::now() >= next_flush {
                out.file.flush().context("cannot write the recording")?;
                next_flush = Instant::now() + Duration::from_secs(1);
            }
            let limit = match flying {
                Some(true) => SILENCE_LIMIT,
                Some(false) => SILENCE_LIMIT_NO_FLIGHT,
                None => FIRST_ANSWER_LIMIT,
            };
            if last_answer.elapsed() > limit || (flying.is_none() && opened.elapsed() > limit) {
                return Ok(End::Silent);
            }
            std::thread::sleep(POLL);
        }
        Ok(End::Stopped)
    }
}
