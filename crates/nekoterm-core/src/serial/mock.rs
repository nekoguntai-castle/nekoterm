//! A scripted serial device for unit tests: records what the session does to the port, can be
//! unplugged and replaced, and counts open handles.

use super::{Env, PortIdentity, SerialSettings};
use serialport::{ClearBuffer, DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One device's state, shared by every handle opened on it.
pub(crate) struct Device {
    pub t0: Instant,
    /// `(time since creation, what happened)`.
    pub log: Mutex<Vec<(Duration, String)>>,
    pub open_handles: AtomicUsize,
    pub incoming: Mutex<VecDeque<u8>>,
    pub hung_up: AtomicBool,
    pub written: Mutex<Vec<u8>>,
    /// Each write sleeps this long (a stalled device).
    pub write_delay: Mutex<Duration>,
}

impl Device {
    pub fn new() -> Arc<Device> {
        Arc::new(Device {
            t0: Instant::now(),
            log: Mutex::new(Vec::new()),
            open_handles: AtomicUsize::new(0),
            incoming: Mutex::new(VecDeque::new()),
            hung_up: AtomicBool::new(false),
            written: Mutex::new(Vec::new()),
            write_delay: Mutex::new(Duration::ZERO),
        })
    }

    pub fn note(&self, what: &str) {
        self.log
            .lock()
            .unwrap()
            .push((self.t0.elapsed(), what.to_string()));
    }

    pub fn events(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(_, s)| s.clone())
            .collect()
    }

    pub fn time_of(&self, what: &str) -> Option<Duration> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .find(|(_, s)| s == what)
            .map(|(t, _)| *t)
    }

    pub fn handles(&self) -> usize {
        self.open_handles.load(Ordering::SeqCst)
    }

    pub fn send(&self, bytes: &[u8]) {
        self.incoming.lock().unwrap().extend(bytes.iter().copied());
    }

    pub fn open_handle(self: &Arc<Device>) -> MockPort {
        self.open_handles.fetch_add(1, Ordering::SeqCst);
        MockPort {
            dev: self.clone(),
            timeout: Duration::from_millis(20),
        }
    }
}

pub(crate) struct MockPort {
    dev: Arc<Device>,
    timeout: Duration,
}

impl Drop for MockPort {
    fn drop(&mut self) {
        self.dev.open_handles.fetch_sub(1, Ordering::SeqCst);
        self.dev.note("drop");
    }
}

impl Read for MockPort {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let t0 = Instant::now();
        loop {
            if self.dev.hung_up.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "unplugged"));
            }
            {
                let mut q = self.dev.incoming.lock().unwrap();
                if !q.is_empty() {
                    let n = buf.len().min(q.len());
                    for b in buf.iter_mut().take(n) {
                        *b = q.pop_front().unwrap_or(0);
                    }
                    return Ok(n);
                }
            }
            if t0.elapsed() >= self.timeout {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timeout"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Write for MockPort {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let d = *self.dev.write_delay.lock().unwrap();
        if !d.is_zero() {
            std::thread::sleep(d);
        }
        if self.dev.hung_up.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "unplugged"));
        }
        self.dev.written.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl SerialPort for MockPort {
    fn name(&self) -> Option<String> {
        Some("mock".into())
    }
    fn baud_rate(&self) -> serialport::Result<u32> {
        Ok(9600)
    }
    fn data_bits(&self) -> serialport::Result<DataBits> {
        Ok(DataBits::Eight)
    }
    fn flow_control(&self) -> serialport::Result<FlowControl> {
        Ok(FlowControl::None)
    }
    fn parity(&self) -> serialport::Result<Parity> {
        Ok(Parity::None)
    }
    fn stop_bits(&self) -> serialport::Result<StopBits> {
        Ok(StopBits::One)
    }
    fn timeout(&self) -> Duration {
        self.timeout
    }
    fn set_baud_rate(&mut self, _b: u32) -> serialport::Result<()> {
        Ok(())
    }
    fn set_data_bits(&mut self, _b: DataBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_flow_control(&mut self, _f: FlowControl) -> serialport::Result<()> {
        Ok(())
    }
    fn set_parity(&mut self, _p: Parity) -> serialport::Result<()> {
        Ok(())
    }
    fn set_stop_bits(&mut self, _s: StopBits) -> serialport::Result<()> {
        Ok(())
    }
    fn set_timeout(&mut self, t: Duration) -> serialport::Result<()> {
        self.timeout = t;
        Ok(())
    }
    fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()> {
        self.dev.note(&format!("rts:{level}"));
        Ok(())
    }
    fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()> {
        self.dev.note(&format!("dtr:{level}"));
        Ok(())
    }
    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        Ok(false)
    }
    fn bytes_to_read(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn bytes_to_write(&self) -> serialport::Result<u32> {
        Ok(0)
    }
    fn clear(&self, _b: ClearBuffer) -> serialport::Result<()> {
        Ok(())
    }
    fn try_clone(&self) -> serialport::Result<Box<dyn SerialPort>> {
        Ok(Box::new(self.dev.open_handle()))
    }
    fn set_break(&self) -> serialport::Result<()> {
        self.dev.note("set_break");
        Ok(())
    }
    fn clear_break(&self) -> serialport::Result<()> {
        self.dev.note("clear_break");
        Ok(())
    }
}

/// The world the fake `open` and `identify` look at: which device (if any) is plugged in at
/// the port name, and who it claims to be.
pub(crate) struct World {
    pub plugged: Mutex<Option<Arc<Device>>>,
    pub identity: Mutex<Option<PortIdentity>>,
    pub opens: AtomicUsize,
}

impl World {
    pub fn new(dev: Option<Arc<Device>>, identity: Option<PortIdentity>) -> Arc<World> {
        Arc::new(World {
            plugged: Mutex::new(dev),
            identity: Mutex::new(identity),
            opens: AtomicUsize::new(0),
        })
    }

    pub fn env(self: &Arc<World>) -> Arc<Env> {
        let (w1, w2) = (self.clone(), self.clone());
        Arc::new(Env {
            open: Box::new(move |_name: &str, _s: &SerialSettings, t: Duration| {
                match w1.plugged.lock().unwrap().as_ref() {
                    Some(d) if !d.hung_up.load(Ordering::SeqCst) => {
                        w1.opens.fetch_add(1, Ordering::SeqCst);
                        let mut p = d.open_handle();
                        p.timeout = t;
                        Ok(Box::new(p) as Box<dyn SerialPort>)
                    }
                    _ => Err(io::Error::new(io::ErrorKind::NotFound, "no such device")),
                }
            }),
            identify: Box::new(move |_name: &str| {
                if w2.plugged.lock().unwrap().is_some() {
                    w2.identity.lock().unwrap().clone()
                } else {
                    None
                }
            }),
        })
    }
}
