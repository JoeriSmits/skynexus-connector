//! A SimConnect connection of its own that reads the flight measurements: a
//! frame block and one definition per variable, so one that MSFS refuses costs
//! only itself. Read-only, and apart from the connection for the live map.
//! For `--flight-record` and for [`crate::flight::runner`].

use super::*;
use crate::flight::recorder::Pace;
use crate::flight::vars::{is_fast, Var};
use crate::sim::flight_vars::{frame_row, FRAME_DATUMS};

const PERIOD_SIM_FRAME: u32 = 3;
const DEF_FRAME: u32 = 1;
const DEF_NAME: u32 = 2;
const REQ_FRAME: u32 = 1;
const REQ_NAME: u32 = 2;
const REQ_STATE: u32 = 3;
/// Definition and request of variable `i` are this plus `i`.
const FIRST_VAR: u32 = 100;
const STATE_EVERY: Duration = Duration::from_secs(2);
/// Messages handled in one go, so a flood never holds the caller.
const AT_ONCE: usize = 2_000;

pub enum Event<'a> {
    /// A flight is loaded, or not any more.
    Flying(bool),
    Title(String),
    Frame(Vec<f64>),
    /// A frame block of this many bytes, with something missing.
    ShortFrame(usize),
    Var(usize, f64),
    /// MSFS refused something: its code, the variable if it was one, a name.
    Refused(u32, Option<usize>, &'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// MSFS closed.
    Quit,
    /// No answer any more.
    Silent,
}

pub struct Feed {
    handle: Handle,
    api: Api,
    vars: Vec<Var>,
    /// The packets that defined a variable, to name one that is refused.
    sent: Vec<(u32, usize)>,
    /// The same for the columns of the frame block.
    sent_frame: Vec<(u32, &'static str)>,
    pace: Pace,
    opened: Instant,
    last_answer: Instant,
    next_state: Instant,
    flying: Option<bool>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        // SAFETY: the handle came from SimConnect_Open and is closed once.
        unsafe {
            (self.api.close)(self.handle);
        }
    }
}

impl Feed {
    pub fn connect(name: &str, vars: Vec<Var>) -> Result<Self, ConnectError> {
        let api = simconnect()?;
        let handle = open(&api, name)?;
        let now = Instant::now();
        let mut feed = Feed {
            handle,
            api,
            vars,
            sent: Vec::new(),
            sent_frame: Vec::new(),
            pace: Pace::Second,
            opened: now,
            last_answer: now,
            next_state: now,
            flying: None,
        };
        for d in &FRAME_DATUMS {
            add_datum(&feed.api, handle, DEF_FRAME, d);
            if let Some(id) = feed.last_packet() {
                feed.sent_frame.push((id, d.name));
            }
        }
        for d in &TITLE_DATUMS {
            add_datum(&feed.api, handle, DEF_NAME, d);
        }
        for i in 0..feed.vars.len() {
            feed.define_var(i);
        }
        feed.request_all();
        Ok(feed)
    }

    /// A refusal comes later, as an exception with the number of the packet.
    fn define_var(&mut self, i: usize) {
        let Some(v) = self.vars.get(i) else { return };
        let (Ok(name), Ok(unit)) = (CString::new(v.name.as_str()), CString::new(v.unit.as_str())) else {
            return;
        };
        // SAFETY: open handle; the strings live until the call returns.
        let hr = unsafe {
            (self.api.add_to_data_definition)(
                self.handle,
                FIRST_VAR + i as u32,
                name.as_ptr(),
                unit.as_ptr(),
                DATATYPE_FLOAT64,
                v.epsilon,
                UNUSED,
            )
        };
        if let (S_OK, Some(id)) = (hr, self.last_packet()) {
            self.sent.push((id, i));
        }
    }

    fn last_packet(&self) -> Option<u32> {
        let mut id = 0;
        // SAFETY: open handle and a valid out-pointer.
        let got = unsafe { (self.api.get_last_sent_packet_id)(self.handle, &mut id) };
        (got == S_OK).then_some(id)
    }

    /// Asking again replaces a request; needed for each flight loaded.
    fn request_all(&mut self) {
        self.request(REQ_NAME, DEF_NAME, PERIOD_SECOND, DATA_REQUEST_FLAG_CHANGED);
        for i in 0..self.vars.len() {
            self.request_var(i);
        }
        self.request_frames();
    }

    fn request_frames(&mut self) {
        let period = if self.pace == Pace::Frame {
            PERIOD_SIM_FRAME
        } else {
            PERIOD_SECOND
        };
        self.request(REQ_FRAME, DEF_FRAME, period, 0);
    }

    fn request_var(&mut self, i: usize) {
        let fast = self.pace == Pace::Frame && self.vars.get(i).is_some_and(|v| is_fast(&v.name));
        let period = if fast { PERIOD_SIM_FRAME } else { PERIOD_SECOND };
        let id = FIRST_VAR + i as u32;
        self.request(id, id, period, DATA_REQUEST_FLAG_CHANGED);
    }

    fn request(&mut self, req: u32, def: u32, period: u32, flags: u32) {
        // SAFETY: open handle, our own definition and request ids.
        unsafe {
            (self.api.request_data_on_sim_object)(self.handle, req, def, OBJECT_ID_USER, period, flags, 0, 0, 0);
        }
    }

    /// Every frame near a runway, once a second elsewhere.
    pub fn set_pace(&mut self, pace: Pace) {
        if pace == self.pace {
            return;
        }
        self.pace = pace;
        self.request_frames();
        for i in 0..self.vars.len() {
            if self.vars.get(i).is_some_and(|v| is_fast(&v.name)) {
                self.request_var(i);
            }
        }
    }

    /// Hands on what MSFS sent since the last call. Never waits.
    pub fn poll(&mut self, on: &mut dyn FnMut(Event<'_>)) -> Result<(), End> {
        let now = Instant::now();
        if now >= self.next_state {
            if let Ok(name) = CString::new(SYSTEM_STATE_SIM) {
                // SAFETY: open handle, a NUL-terminated name that outlives the call.
                unsafe { (self.api.request_system_state)(self.handle, REQ_STATE, name.as_ptr()) };
            }
            self.next_state = now + STATE_EVERY;
        }
        for _ in 0..AT_ONCE {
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
            self.last_answer = now;
            match head.id {
                RECV_ID_QUIT => return Err(End::Quit),
                RECV_ID_EXCEPTION => {
                    if let Some((code, packet, _)) = parse_exception(msg) {
                        let i = self.sent.iter().find(|s| s.0 == packet).map(|s| s.1);
                        let column = || self.sent_frame.iter().find(|s| s.0 == packet).map_or("?", |s| s.1);
                        let name = i
                            .and_then(|i| self.vars.get(i))
                            .map_or_else(column, |v| v.name.as_str());
                        on(Event::Refused(code, i, name));
                    }
                }
                RECV_ID_SYSTEM_STATE => {
                    if let Some((REQ_STATE, value)) = parse_system_state(msg) {
                        let flying = value == 1;
                        if self.flying != Some(flying) {
                            if flying && self.flying.is_some() {
                                self.request_all();
                            }
                            self.flying = Some(flying);
                            on(Event::Flying(flying));
                        }
                    }
                }
                RECV_ID_SIMOBJECT_DATA => {
                    let Some(od) = parse_object_data(msg) else { continue };
                    match od.request_id {
                        REQ_FRAME => match frame_row(od.data) {
                            Some(row) => on(Event::Frame(row)),
                            None => on(Event::ShortFrame(od.data.len())),
                        },
                        REQ_NAME => {
                            if let Some(title) = decode_title(od.data) {
                                on(Event::Title(title));
                            }
                        }
                        req => {
                            let i = req.checked_sub(FIRST_VAR).map(|i| i as usize);
                            if let (Some(i), Some(v)) = (i, od.data.first_chunk::<8>()) {
                                on(Event::Var(i, f64::from_le_bytes(*v)));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let limit = match self.flying {
            Some(true) => SILENCE_LIMIT,
            Some(false) => SILENCE_LIMIT_NO_FLIGHT,
            None => FIRST_ANSWER_LIMIT,
        };
        if self.last_answer.elapsed() > limit || (self.flying.is_none() && self.opened.elapsed() > limit) {
            return Err(End::Silent);
        }
        Ok(())
    }
}
