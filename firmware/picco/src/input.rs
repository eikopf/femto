use crate::light_command::LightCommand;
use esp_idf_svc::hal::{
    delay::TickType,
    gpio::{Input, InterruptType, Output, PinDriver},
    i2c::I2cDriver,
    task,
};
use femto_picco_board::{
    input::{Buttons, Press, Switch, Turn, ViewGate},
    orientation::Orientation,
    touch::{Gesture, MAX_REPORT, Touch},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub enum Event {
    /// The power button: sleep while reading, select inside menus.
    Power,
    /// Opens the menu or activates its selection.
    Select,
    Back,
    /// A page button, named for its turn in the lower-forward arrangement.
    Button(Turn),
    Swipe(Turn),
    /// A reading gesture that is not a page turn.
    Gesture(femto_reader::ui::Gesture),
    /// A turn that is already in reading direction.
    Turn(Turn),
    /// A menu entry named over the diagnostic console.
    Choose,
    Tap {
        x: u16,
        y: u16,
    },
}

pub struct TouchDevice {
    bus: I2cDriver<'static>,
    irq: PinDriver<'static, Input>,
    reset: PinDriver<'static, Output>,
    gestures: Touch,
    enabled: bool,
    frontlight: femto_picco_board::frontlight::Frontlight,
    charger: Option<femto_picco_board::battery::Charger>,
}

impl TouchDevice {
    pub fn new(
        bus: I2cDriver<'static>,
        irq: PinDriver<'static, Input>,
        reset: PinDriver<'static, Output>,
    ) -> Result<Self, String> {
        let mut device = Self {
            bus,
            irq,
            reset,
            gestures: Touch::default(),
            enabled: true,
            frontlight: Default::default(),
            charger: None,
        };
        if let Err(error) = device.initialize() {
            log::warn!("Touch disabled during initialization: {error}");
            device.enabled = false;
        }
        device.charger =
            femto_picco_board::battery::Charger::detect(&mut ChargerRegisters(&mut device.bus));
        log::info!(
            "Touch ready={}; charger={:?}",
            device.enabled,
            device.charger
        );
        Ok(device)
    }

    fn initialize(&mut self) -> Result<(), String> {
        for (high, ms) in [(true, 1), (false, 10), (true, 50)] {
            if high {
                self.reset.set_high()
            } else {
                self.reset.set_low()
            }
            .map_err(|e| e.to_string())?;
            thread::sleep(Duration::from_millis(ms));
        }
        let mut report = [0; MAX_REPORT];
        for _ in 0..4 {
            if self.irq.is_high() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
            self.read_report(&mut report)?;
        }
        let mut mode = self.mode(&mut report)?;
        if mode == 0xff {
            // Launch the installed application, without writing touch firmware.
            let mut packet = [4, 0, 11, 0, 0x40, 0, 1, 0x3b, 0, 0, 0, 0, 0x17];
            let mut crc = 0xffff_u16;
            for byte in &packet[6..10] {
                crc ^= u16::from(*byte) << 8;
                for _ in 0..8 {
                    crc = if crc & 0x8000 != 0 {
                        (crc << 1) ^ 0x1021
                    } else {
                        crc << 1
                    };
                }
            }
            packet[10..12].copy_from_slice(&crc.to_le_bytes());
            self.write(&packet)?;
            self.wait_irq()?;
            self.read_report(&mut report)?;
            thread::sleep(Duration::from_millis(50));
            mode = self.mode(&mut report)?;
        }
        if mode != 0xf7 {
            return Err(format!("Touch application mode not confirmed: {mode:02x}"));
        }
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.bus
            .write(0x24, data, TickType::new_millis(20).ticks())
            .map_err(|e| e.to_string())
    }
    fn wait_irq(&self) -> Result<(), String> {
        let start = Instant::now();
        while self.irq.is_high() {
            if start.elapsed() >= Duration::from_millis(500) {
                return Err("Touch IRQ timeout".into());
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
    fn mode(&mut self, report: &mut [u8; MAX_REPORT]) -> Result<u8, String> {
        for _ in 0..3 {
            self.write(&[1, 0])?;
            self.wait_irq()?;
            let len = self.read_report(report)?;
            if len >= 3 && matches!(report[2], 0xf7 | 0xff) {
                return Ok(report[2]);
            }
        }
        Err("Touch descriptor unavailable".into())
    }
    fn read_report(&mut self, report: &mut [u8; MAX_REPORT]) -> Result<usize, String> {
        let mut header = [0; 2];
        let timeout = TickType::new_millis(20).ticks();
        self.bus
            .read(0x24, &mut header, timeout)
            .map_err(|e| e.to_string())?;
        let len = usize::from(u16::from_le_bytes(header));
        if len == 0 {
            return Ok(0);
        }
        if !(2..=MAX_REPORT).contains(&len) {
            return Err("Invalid touch report length".into());
        }
        self.bus
            .read(0x24, &mut report[..len], timeout)
            .map_err(|e| e.to_string())?;
        if report[..2] != header {
            return Err("Touch report length changed".into());
        }
        Ok(len)
    }
    fn poll(&mut self, now: u64) -> Result<Option<Event>, String> {
        self.gestures.expire(now);
        if self.gestures.held(now).is_some() {
            return Ok(Some(Event::Gesture(femto_reader::ui::Gesture::Hold)));
        }
        if !self.enabled || self.irq.is_high() {
            return Ok(None);
        }
        let mut report = [0; MAX_REPORT];
        let len = self.read_report(&mut report)?;
        if len < 3 {
            self.gestures.cancel();
            return Ok(None);
        }
        Ok(self
            .gestures
            .report(&report[..len], now)
            .map(|gesture| match gesture {
                Gesture::Tap { x, y } => Event::Tap { x, y },
                Gesture::Swipe(turn) => Event::Swipe(turn),
                Gesture::Slide { up: true } => Event::Gesture(femto_reader::ui::Gesture::SwipeUp),
                Gesture::Slide { up: false } => {
                    Event::Gesture(femto_reader::ui::Gesture::SwipeDown)
                }
                Gesture::Hold { .. } => Event::Gesture(femto_reader::ui::Gesture::Hold),
            }))
    }
}

struct LightRegisters<'a>(&'a mut I2cDriver<'static>);
struct ChargerRegisters<'a>(&'a mut I2cDriver<'static>);

impl femto_picco_board::battery::Registers for ChargerRegisters<'_> {
    type Error = String;
    fn read(&mut self, address: u8, register: u8) -> Result<u8, String> {
        read_register(self.0, address, register)
    }
}

fn read_register(bus: &mut I2cDriver<'static>, address: u8, register: u8) -> Result<u8, String> {
    let mut value = [0];
    let timeout = TickType::new_millis(50).ticks();
    bus.write_read(address, &[register], &mut value, timeout)
        .map_err(|error| format!("I2C address={address:#04x} register={register:#04x}: {error}"))?;
    Ok(value[0])
}

impl femto_picco_board::frontlight::Registers for LightRegisters<'_> {
    type Error = String;
    fn read(&mut self, register: u8) -> Result<u8, String> {
        read_register(self.0, 0x38, register)
    }
    fn write(&mut self, register: u8, value: u8) -> Result<(), String> {
        self.0
            .write(0x38, &[register, value], TickType::new_millis(20).ticks())
            .map_err(|e| format!("frontlight write register {register:#04x}: {e}"))
    }
    fn delay_ms(&mut self, ms: u32) {
        thread::sleep(Duration::from_millis(ms.into()));
    }
}
enum Command {
    Light(LightCommand),
    View {
        generation: u64,
        orientation: Orientation,
        paused: bool,
        reply: SyncSender<()>,
    },
}

/// Wakes the input task from its wait for a control. It holds the task's
/// handle only while the task runs.
#[derive(Clone, Default)]
struct Waker(Arc<Mutex<usize>>);
const WAKE: core::num::NonZeroU32 = core::num::NonZeroU32::MIN;
impl Waker {
    fn wake(&self) {
        if let Ok(handle) = self.0.lock()
            && *handle != 0
        {
            unsafe { task::notify(*handle as _, WAKE) };
        }
    }
    fn set(&self, handle: usize) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) = handle;
    }
}

/// The controls set up by [`listen`], as pin numbers plus one.
static WAKING: [core::sync::atomic::AtomicU8; 5] =
    [const { core::sync::atomic::AtomicU8::new(0) }; 5];

/// Undoes [`listen`] before a restart. A restart resets the processor
/// and not the pins, and whatever starts next inherits them: the stock
/// recovery application, which installs updates, restarted about once a
/// second without end when it started with these settings in place, until
/// a reset of the whole chip cleared them.
extern "C" fn release_controls() {
    use esp_idf_svc::sys;
    for pin in &WAKING {
        let pin = pin.swap(0, Ordering::Relaxed);
        if pin != 0 {
            let pin = i32::from(pin - 1);
            unsafe {
                sys::gpio_intr_disable(pin);
                sys::gpio_wakeup_disable(pin);
                sys::gpio_set_intr_type(pin, sys::gpio_int_type_t_GPIO_INTR_DISABLE);
            }
        }
    }
}

/// Has a control wake the processor from light sleep and then the input
/// task, while it is at the level [`wake_at`] names. The driver stops
/// listening to a control that has woken the task, which is what keeps a
/// held one from doing so without end; [`PinDriver::enable_interrupt`]
/// listens again.
fn listen(pin: &mut PinDriver<'static, Input>, handle: usize) -> Result<(), String> {
    let slot = WAKING
        .iter()
        .find(|slot| slot.load(Ordering::Relaxed) == 0)
        .ok_or("too many controls")?;
    slot.store(pin.pin() + 1, Ordering::Relaxed);
    // Only a notification is sent, which an interrupt handler may do.
    unsafe {
        pin.subscribe(move || {
            task::notify_and_yield(handle as _, WAKE);
        })
    }
    .map_err(|e| e.to_string())
}

/// Chooses the level at which a control set up by [`listen`] wakes.
fn wake_at(pin: &mut PinDriver<'static, Input>, low: bool) -> Result<(), String> {
    use esp_idf_svc::sys;
    let (interrupt, wake) = if low {
        (
            InterruptType::LowLevel,
            sys::gpio_int_type_t_GPIO_INTR_LOW_LEVEL,
        )
    } else {
        (
            InterruptType::HighLevel,
            sys::gpio_int_type_t_GPIO_INTR_HIGH_LEVEL,
        )
    };
    pin.set_interrupt_type(interrupt)
        .map_err(|e| e.to_string())?;
    sys::esp!(unsafe { sys::gpio_wakeup_enable(pin.pin().into(), wake) }).map_err(|e| e.to_string())
}

/// A button or the touch line, which rests high.
fn wake_on_low(pin: &mut PinDriver<'static, Input>, handle: usize) -> Result<(), String> {
    listen(pin, handle)?;
    wake_at(pin, true)
}

pub struct InputTask {
    events: Receiver<(u64, Instant, Event)>,
    battery: Arc<Mutex<Option<(Instant, femto_picco_board::battery::Sample)>>>,
    commands: SyncSender<Command>,
    waker: Waker,
    stop: Arc<AtomicBool>,
    long_presses: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    generation: u64,
    /// An event taken off the queue by [`Self::wait`] for [`Self::next`].
    waited: std::cell::RefCell<Option<(u64, Instant, Event)>>,
}

/// How often the controls are sampled while one is in use. Otherwise the
/// task waits for one to be touched, so that the processor can stay in light
/// sleep; every sample wakes it for about three milliseconds.
const ACTIVE_SAMPLE: Duration = Duration::from_millis(10);
/// The rate when the controls cannot wake the task. It adds at most its
/// period to the 30 ms a press takes to be accepted, and is shorter than a
/// press.
const IDLE_SAMPLE: Duration = Duration::from_millis(30);
/// How long after the last use the controls are sampled, which covers the
/// gaps inside a gesture and the long-press threshold.
const ACTIVE_FOR: Duration = Duration::from_millis(600);
/// How often the battery is read.
const BATTERY_EVERY: Duration = Duration::from_secs(30);

impl InputTask {
    pub fn start(
        mut previous: PinDriver<'static, Input>,
        mut next: PinDriver<'static, Input>,
        mut select: PinDriver<'static, Input>,
        mut switch: PinDriver<'static, Input>,
        mut touch: Option<TouchDevice>,
        mut read_battery: impl FnMut() -> Option<[u16; 3]> + Send + 'static,
    ) -> Result<Self, String> {
        let (sender, events) = mpsc::sync_channel(8);
        let (commands, requests) = mpsc::sync_channel::<Command>(4);
        let battery = Arc::new(Mutex::new(None));
        let battery_sample = battery.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let long_presses = Arc::new(AtomicBool::new(false));
        let long = long_presses.clone();
        let waker = Waker::default();
        let running = waker.clone();
        let worker = thread::Builder::new()
            .name("femto-input".into())
            .stack_size(8192)
            .spawn(move || {
                let started = Instant::now();
                let mut buttons = Buttons::default();
                let mut power_button = Buttons::default();
                let mut side = Switch::default();
                let mut touch_errors = 0;
                let mut battery_at: Option<Instant> = None;
                let mut view = ViewGate::default();
                let mut used = Instant::now();
                let mut request = None;
                let handle = task::current().map_or(0, |handle| handle as usize);
                running.set(handle);
                let woken = (|| {
                    if handle == 0 {
                        return Err("no task handle".to_string());
                    }
                    esp_idf_svc::sys::esp!(unsafe {
                        esp_idf_svc::sys::esp_register_shutdown_handler(Some(release_controls))
                    })
                    .map_err(|e| e.to_string())?;
                    wake_on_low(&mut previous, handle)?;
                    wake_on_low(&mut next, handle)?;
                    wake_on_low(&mut select, handle)?;
                    listen(&mut switch, handle)?;
                    if let Some(device) = &mut touch {
                        wake_on_low(&mut device.irq, handle)?;
                    }
                    esp_idf_svc::sys::esp!(unsafe {
                        esp_idf_svc::sys::esp_sleep_enable_gpio_wakeup()
                    })
                    .map_err(|e| e.to_string())
                })()
                .inspect_err(|error| log::warn!("Controls are sampled, not awaited: {error}"))
                .is_ok();
                while !stopped.load(Ordering::Relaxed) {
                    if battery_at.is_none_or(|at| at.elapsed() >= BATTERY_EVERY) {
                        let adc_mv = read_battery();
                        let charger = touch.as_mut().and_then(|device| {
                            device
                                .charger?
                                .status(&mut ChargerRegisters(&mut device.bus))
                                .inspect_err(|error| log::warn!("Charger status read: {error}"))
                                .ok()
                        });
                        let now = Instant::now();
                        if let Ok(mut slot) = battery_sample.lock() {
                            *slot = Some((
                                now,
                                femto_picco_board::battery::Sample::from_readings(adc_mv, charger),
                            ));
                        }
                        battery_at = Some(now);
                    }
                    if let Some(command) = request.take().or_else(|| requests.try_recv().ok()) {
                        match command {
                            Command::View {
                                generation: next,
                                orientation,
                                paused: pause,
                                reply,
                            } => {
                                if !view.change(next, pause) {
                                    break;
                                }
                                if let Some(device) = &mut touch {
                                    device.gestures.set_orientation(orientation);
                                    device.gestures.cancel();
                                }
                                let _ = reply.try_send(());
                            }
                            Command::Light(command) => {
                                command.execute(Instant::now(), |brightness, warmth| {
                                    match &mut touch {
                                        Some(device) => device
                                            .frontlight
                                            .apply(
                                                &mut LightRegisters(&mut device.bus),
                                                brightness,
                                                warmth,
                                            )
                                            .map_err(|e| format!("Frontlight: {e:?}")),
                                        None => Err("Frontlight I2C unavailable".into()),
                                    }
                                });
                            }
                        }
                    }
                    let now = started.elapsed().as_millis() as u64;
                    let buttons_generation =
                        view.buttons(previous.is_high() && next.is_high() && select.is_high());
                    let send = |event| {
                        if let Some(generation) = buttons_generation {
                            let _ = sender.try_send((generation, Instant::now(), event));
                        }
                    };
                    if power_button
                        .sample(select.is_low(), false, now, false)
                        .is_some()
                    {
                        send(Event::Power);
                    }
                    match buttons.sample(
                        previous.is_low(),
                        next.is_low(),
                        now,
                        long.load(Ordering::Relaxed),
                    ) {
                        Some(Press::Short(turn)) => send(Event::Button(turn)),
                        Some(Press::Long(_)) => send(Event::Back),
                        None => {}
                    }
                    let was = side.settled();
                    let moved = side.sample(switch.is_low(), now);
                    if side.settled() != was {
                        log::info!("Side switch: contact closed={:?}", side.settled());
                    }
                    if moved.is_some()
                        && let Some(generation) = view.touch()
                    {
                        let _ = sender.try_send((
                            generation,
                            Instant::now(),
                            Event::Gesture(femto_reader::ui::Gesture::Switch),
                        ));
                    }
                    if let Some(device) = &mut touch {
                        match device.poll(now) {
                            Ok(event) => {
                                touch_errors = 0;
                                if let Some(event) = event {
                                    if let Some(generation) = view.touch() {
                                        let _ =
                                            sender.try_send((generation, Instant::now(), event));
                                    }
                                }
                            }
                            Err(error) => {
                                device.gestures.cancel();
                                touch_errors += 1;
                                if touch_errors >= 3 {
                                    log::error!("Touch disabled after repeated errors: {error}");
                                    device.enabled = false;
                                }
                            }
                        }
                    }
                    let touched = touch
                        .as_ref()
                        .is_some_and(|device| device.enabled && device.irq.is_low());
                    let moving = side.settled() != Some(switch.is_low());
                    if touched || moving || previous.is_low() || next.is_low() || select.is_low() {
                        used = Instant::now();
                    }
                    if used.elapsed() < ACTIVE_FOR || !woken {
                        // A request cuts the wait short and is served next.
                        request = requests
                            .recv_timeout(if woken { ACTIVE_SAMPLE } else { IDLE_SAMPLE })
                            .ok();
                        continue;
                    }
                    // A control that is low wakes the task at once. One that
                    // cannot be read is not listened to: nothing would
                    // release it.
                    let _ = previous.enable_interrupt();
                    let _ = next.enable_interrupt();
                    let _ = select.enable_interrupt();
                    // The switch rests at either level and wakes at the other.
                    if let Some(closed) = side.settled()
                        && wake_at(&mut switch, !closed).is_ok()
                    {
                        let _ = switch.enable_interrupt();
                    }
                    if let Some(device) = touch.as_mut().filter(|device| device.enabled) {
                        let _ = device.irq.enable_interrupt();
                    }
                    let due = battery_at
                        .map_or(Duration::ZERO, |at| BATTERY_EVERY.saturating_sub(at.elapsed()));
                    task::wait_notification(TickType::from(due).ticks());
                }
                running.set(0);
                release_controls();
                unsafe { esp_idf_svc::sys::esp_unregister_shutdown_handler(Some(release_controls)) };
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            events,
            battery,
            commands,
            waker,
            stop,
            long_presses,
            worker: Some(worker),
            generation: 0,
            waited: Default::default(),
        })
    }
    /// Long page-button presses mean back, which delays short presses until
    /// release; reading keeps them immediate.
    pub fn set_long_presses(&self, enabled: bool) {
        self.long_presses.store(enabled, Ordering::Relaxed);
    }
    pub fn battery(&self) -> Option<femto_picco_board::battery::Sample> {
        self.battery
            .lock()
            .ok()?
            .as_ref()
            .filter(|(at, _)| at.elapsed() <= Duration::from_secs(60))
            .map(|(_, sample)| *sample)
    }
    pub fn set_light(&self, brightness: u8, warmth: u8) -> Result<(), String> {
        let (command, reply) = LightCommand::new(brightness, warmth);
        self.commands
            .try_send(Command::Light(command))
            .map_err(|e| format!("Frontlight command unavailable: {e}"))?;
        self.waker.wake();
        reply.wait()
    }
    pub fn set_view(&mut self, orientation: Orientation, paused: bool) -> Result<(), String> {
        let generation = self
            .generation
            .checked_add(1)
            .ok_or("Input generation exhausted")?;
        let (reply, result) = mpsc::sync_channel(1);
        self.commands
            .try_send(Command::View {
                generation,
                orientation,
                paused,
                reply,
            })
            .map_err(|_| "Input view command unavailable".to_string())?;
        self.waker.wake();
        result
            .recv_timeout(Duration::from_secs(1))
            .map_err(|_| "Input view result unknown: stop rendering".to_string())?;
        self.generation = generation;
        Ok(())
    }
    /// Waits up to `limit` for an event, which [`Self::next`] then returns.
    pub fn wait(&self, limit: Duration) {
        let mut waited = self.waited.borrow_mut();
        if waited.is_none() {
            *waited = self.events.recv_timeout(limit).ok();
        }
    }
    pub fn next(&self) -> Option<Event> {
        let mut waited = self.waited.borrow_mut().take();
        while let Some((generation, at, event)) =
            waited.take().or_else(|| self.events.try_recv().ok())
        {
            if generation == self.generation && at.elapsed() <= Duration::from_secs(3) {
                return Some(event);
            }
        }
        None
    }
}

impl Drop for InputTask {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.waker.wake();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
