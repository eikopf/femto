//! Records on the card for a reader with no console attached: faults in
//! `crash.log`, and battery and power figures in `power.log`. Each entry is
//! one line in the data directory.
use esp_idf_svc::sys;
use std::{
    fmt::Arguments,
    fs,
    io::Write,
    sync::atomic::{AtomicU8, AtomicU32, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const DIRECTORY: &str = "/sdcard/femto";
/// Past this size a log becomes the previous one and a new one starts.
const KEPT: u64 = 64 * 1024;

/// Appends an entry with the firmware version, the time since start and,
/// when the clock is set, the time of day. Fails silently: this runs while
/// the reader is already failing, and the card may be what failed.
fn append(name: &str, entry: Arguments) {
    let (log, previous) = (
        format!("{DIRECTORY}/{name}.log"),
        format!("{DIRECTORY}/{name}.old"),
    );
    if fs::metadata(&log).is_ok_and(|log| log.len() > KEPT) {
        // FAT rename does not replace an existing file.
        let _ = fs::remove_file(&previous);
        let _ = fs::rename(&log, previous);
    }
    let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(log) else {
        return;
    };
    let up = unsafe { sys::esp_timer_get_time() } / 1_000_000;
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    let _ = writeln!(
        log,
        "{} up {up} s, unix {}: {entry}",
        crate::update::running(),
        if crate::clock::ready() { unix } else { 0 },
    );
    let _ = log.sync_all();
}

fn record(entry: Arguments) {
    append("crash", entry);
}

/// Battery and power figures over time, from which battery life can be
/// read without instruments: one line at start, every ten minutes awake,
/// and before sleep.
pub struct PowerLog {
    at: std::time::Instant,
    /// Microseconds since start, of them in light sleep, and the number of
    /// light sleeps, at the last line.
    seen: (i64, u64, u64),
    /// Pages turned since the last line.
    pages: u32,
    /// How long the radio was kept awake since the last line, and since
    /// when it has been.
    radio: std::time::Duration,
    radio_since: Option<std::time::Instant>,
}
/// What the reader was set to when a line was written; each changes what
/// the battery figures mean.
pub struct Conditions {
    pub battery: Option<femto_picco_board::battery::Sample>,
    pub frontlight: u8,
    pub wifi: &'static str,
}
impl PowerLog {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(600);
    pub fn start(conditions: Conditions) -> Self {
        let mut log = Self {
            at: std::time::Instant::now(),
            seen: (0, 0, 0),
            pages: 0,
            radio: std::time::Duration::ZERO,
            radio_since: None,
        };
        log.line(started(), conditions);
        log
    }
    /// Whether a line is due; the caller then gathers the conditions.
    pub fn due(&self) -> bool {
        self.at.elapsed() >= Self::EVERY
    }
    pub fn page(&mut self) {
        self.pages += 1;
    }
    /// Notes whether the radio is being kept awake between beacons.
    pub fn radio(&mut self, awake: bool) {
        match (awake, self.radio_since) {
            (true, None) => self.radio_since = Some(std::time::Instant::now()),
            (false, Some(since)) => {
                self.radio += since.elapsed();
                self.radio_since = None;
            }
            _ => {}
        }
    }
    /// The share of the time since the last line that the processor spent
    /// in light sleep is the figure that says what reading costs.
    pub fn line(&mut self, event: &str, conditions: Conditions) {
        let Conditions {
            battery,
            frontlight,
            wifi,
        } = conditions;
        let (slept, sleeps) = crate::power::light_sleep().unwrap_or((0, 0));
        let now = (unsafe { sys::esp_timer_get_time() }, slept, sleeps);
        let (elapsed, slept, sleeps) = (
            now.0 - self.seen.0,
            now.1.saturating_sub(self.seen.1),
            now.2.saturating_sub(self.seen.2),
        );
        self.seen = now;
        self.at = std::time::Instant::now();
        let asleep = if elapsed > 0 {
            100 * slept / elapsed as u64
        } else {
            0
        };
        // The time awake so far counts towards this line.
        let held = self.radio_since.is_some();
        self.radio(false);
        self.radio(held);
        let radio = if elapsed > 0 {
            100 * self.radio.as_micros() as u64 / elapsed as u64
        } else {
            0
        };
        let pages = self.pages;
        (self.radio, self.pages) = (std::time::Duration::ZERO, 0);
        let rest = format!(
            "light sleep {asleep}% in {sleeps} sleeps over {} s, radio awake {radio}%, {pages} pages, frontlight {frontlight}, {wifi}",
            elapsed / 1_000_000
        );
        match battery {
            Some(battery) => append(
                "power",
                format_args!(
                    "{event}, battery {} mV {}% {:?}, {rest}",
                    battery.millivolts.unwrap_or(0),
                    battery.percentage.unwrap_or(0),
                    battery.power,
                ),
            ),
            None => append(
                "power",
                format_args!("{event}, battery unread, {rest}"),
            ),
        }
    }
}

/// Why this start happened, so that a reader found awake, asleep or
/// restarted with nobody watching can be explained afterwards.
fn started() -> &'static str {
    match unsafe { sys::esp_reset_reason() } {
        sys::esp_reset_reason_t_ESP_RST_POWERON => "start at power on",
        sys::esp_reset_reason_t_ESP_RST_SW => "start after a requested restart",
        sys::esp_reset_reason_t_ESP_RST_USB => "start after a reset over USB",
        sys::esp_reset_reason_t_ESP_RST_DEEPSLEEP => match unsafe { sys::esp_sleep_get_wakeup_cause() } {
            sys::esp_sleep_source_t_ESP_SLEEP_WAKEUP_EXT1 => "wake by the power button",
            sys::esp_sleep_source_t_ESP_SLEEP_WAKEUP_TIMER => "wake by the timer",
            _ => "wake by an unexpected source",
        },
        sys::esp_reset_reason_t_ESP_RST_PANIC
        | sys::esp_reset_reason_t_ESP_RST_INT_WDT
        | sys::esp_reset_reason_t_ESP_RST_TASK_WDT
        | sys::esp_reset_reason_t_ESP_RST_BROWNOUT => "start after a fault",
        _ => "start after another reset",
    }
}

/// Records every panic before it is reported as usual.
pub fn install() {
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let thread = std::thread::current();
        record(format_args!(
            "panic in {}: {panic}",
            thread.name().unwrap_or("unnamed thread")
        ));
        usual(panic);
    }));
}

/// What survives a restart and deep sleep, but not a power cycle: the stops
/// in a row with no input between them, and the last stop's error for the
/// next start to record. The mark says this firmware wrote them.
#[unsafe(link_section = ".rtc_noinit")]
static MARK: AtomicU32 = AtomicU32::new(0);
#[unsafe(link_section = ".rtc_noinit")]
static STOPS: AtomicU32 = AtomicU32::new(0);
#[unsafe(link_section = ".rtc_noinit")]
static ERROR_LEN: AtomicU32 = AtomicU32::new(0);
#[unsafe(link_section = ".rtc_noinit")]
static ERROR: [AtomicU8; 160] = [const { AtomicU8::new(0) }; 160];
const WRITTEN: u32 = 0x73_74_6f_70;
/// A fault that returns at every start would otherwise restart the reader
/// until the battery is empty.
const RESTARTS: u32 = 2;

/// An input was handled, so the reader works: later stops count afresh.
pub fn working() {
    STOPS.store(0, Ordering::Relaxed);
}

/// Leaves a reader that stopped with an error it could not handle usable
/// again. `run` has returned, so nothing reads the buttons and the card is
/// unmounted: the reader restarts, and after stopping at several starts in
/// a row it sleeps until the power button is pressed instead. The next
/// start records the error.
pub fn recover(error: &str) -> ! {
    let stops = if MARK.swap(WRITTEN, Ordering::Relaxed) == WRITTEN {
        STOPS.load(Ordering::Relaxed)
    } else {
        0
    };
    let kept = error.as_bytes().iter().zip(&ERROR);
    ERROR_LEN.store(kept.len() as u32, Ordering::Relaxed);
    for (byte, slot) in kept {
        slot.store(*byte, Ordering::Relaxed);
    }
    if stops < RESTARTS {
        STOPS.store(stops + 1, Ordering::Relaxed);
        unsafe { sys::esp_restart() }
    }
    // A press of the power button gets the same number of attempts again.
    STOPS.store(0, Ordering::Relaxed);
    crate::power::enter(None)
}

/// Records a stop the previous start kept for this one.
fn note_stop() {
    if MARK.load(Ordering::Relaxed) != WRITTEN {
        return;
    }
    let length = ERROR_LEN.swap(0, Ordering::Relaxed) as usize;
    if length == 0 || length > ERROR.len() {
        return;
    }
    let error: Vec<u8> = ERROR[..length]
        .iter()
        .map(|byte| byte.load(Ordering::Relaxed))
        .collect();
    let (error, stops) = (String::from_utf8_lossy(&error), STOPS.load(Ordering::Relaxed));
    log::warn!("Previous start stopped: {error}");
    match stops {
        0 => record(format_args!("stopped: {error}; slept after {} stops in a row", RESTARTS + 1)),
        stops => record(format_args!("stopped: {error}; restarted, stop {stops} in a row")),
    }
}

/// Records a start that followed a fault or a stop. Called once the card is
/// mounted.
/// A fault the panic hook could not record, such as a watchdog or a memory
/// access, leaves only this.
pub fn note_restart() {
    note_stop();
    let reason = match unsafe { sys::esp_reset_reason() } {
        sys::esp_reset_reason_t_ESP_RST_PANIC => "a panic or processor exception",
        sys::esp_reset_reason_t_ESP_RST_INT_WDT => "the interrupt watchdog",
        sys::esp_reset_reason_t_ESP_RST_TASK_WDT => "the task watchdog",
        sys::esp_reset_reason_t_ESP_RST_BROWNOUT => "a brownout",
        // Power-on, deep sleep, a requested restart, and the watchdog
        // reset the update tools use.
        _ => return,
    };
    log::warn!("Restarted after {reason}");
    record(format_args!("restarted after {reason}"));
}
