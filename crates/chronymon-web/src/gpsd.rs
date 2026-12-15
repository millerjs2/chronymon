//! gpsd's newest reports, read live for the GNSS Status page.
//!
//! Nothing here is stored.  The database keeps what chronymond records;
//! the satellites in the sky and the position are only held, the newest
//! report of each kind per device, from one WATCH connection to gpsd
//! that this server keeps open.  Each report is stamped with this
//! server's receipt time and its age computed from that: gpsd's own
//! times are not to be trusted, a SKY that lists satellites carrying
//! 2019 on a receiver whose TPV says 2026.

use std::collections::BTreeMap;
use std::io;
use std::io::BufRead as _;
use std::io::BufReader;
use std::io::Write as _;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use serde_json::Value;
use serde_json::json;

/// gpsd's port, when an address names none.
const DEFAULT_PORT: u16 = 2947;

/// The request that makes gpsd send its reports as JSON, one a line.
const WATCH: &[u8] = b"?WATCH={\"enable\":true,\"json\":true};\n";

/// Pause before reconnecting, after a connection ends or is refused.
const RECONNECT: Duration = Duration::from_secs(1);

/// A connection silent this long is taken as gone.  gpsd reports about
/// once a second, a receiver without a fix included, so a minute of
/// nothing means gpsd itself has stopped answering.
const SILENT: Duration = Duration::from_secs(60);

/// The TPV fields the page shows: the fix, the position and its errors.
const TPV_FIELDS: &[&str] = &[
    "mode", "status", "lat", "lon", "altMSL", "eph", "epv", "sep", "time",
];

/// The SKY fields the page shows: the dilutions and the counts.
const SKY_FIELDS: &[&str] = &[
    "uSat", "nSat", "gdop", "hdop", "pdop", "tdop", "vdop", "xdop", "ydop",
];

/// The satellite fields the sky plot and the table show.
const SATELLITE_FIELDS: &[&str] = &["PRN", "gnssid", "svid", "az", "el", "ss", "used", "health"];

/// One report, its device and the fields the page shows.
#[derive(Debug, Clone, PartialEq)]
enum Report {
    /// A device's fix and position.
    Tpv { device: String, fields: Value },
    /// A device's dilutions and satellites, from a SKY that lists them.
    Sky { device: String, fields: Value },
}

/// The newest report of each kind from one device, with when this
/// server received it.
#[derive(Debug, Default)]
struct Device {
    /// The newest TPV's fields, and when it came.
    tpv: Option<(Value, Instant)>,
    /// The newest SKY's fields, and when it came.
    sky: Option<(Value, Instant)>,
}

/// What the reader thread leaves for the server.
#[derive(Debug, Default)]
struct State {
    /// Whether gpsd is connected and reporting.
    up: bool,
    /// Why it is not, when it is not.
    down: Option<String>,
    /// Each device's newest reports, by its name in gpsd.
    devices: BTreeMap<String, Device>,
}

/// The live reports: the reader thread, when gpsd is configured, and the
/// state it keeps.  Cloning shares the state.
#[derive(Debug, Clone)]
pub(crate) struct Live {
    /// gpsd's address, `host:port`, or none when not configured.
    address: Option<String>,
    /// The reader's state, shared with the thread.
    state: Arc<Mutex<State>>,
}

/// Parse a command-line `host[:port]` into an address with a port.
pub(crate) fn address(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("gpsd's address is empty".to_owned());
    }
    // A bare host, or a bracketed IPv6 address without a port.
    let has_port = match text.rsplit_once(':') {
        Some((host, port)) => {
            port.parse::<u16>().is_ok() && (!host.contains(':') || host.ends_with(']'))
        }
        None => false,
    };
    Ok(if has_port {
        text.to_owned()
    } else {
        format!("{text}:{DEFAULT_PORT}")
    })
}

/// The fields of `value` named in `names`, the others dropped.
fn pick(value: &Value, names: &[&str]) -> Value {
    Value::Object(
        names
            .iter()
            .filter_map(|name| value.get(*name).map(|v| ((*name).to_owned(), v.clone())))
            .collect(),
    )
}

/// The report one line of gpsd's says, if it is one the page shows.  A
/// SKY of dilutions alone can disagree with one that lists satellites,
/// so only the latter is taken.
fn report(line: &str) -> Option<Report> {
    let value: Value = serde_json::from_str(line).ok()?;
    let device = value.get("device")?.as_str()?.to_owned();
    match value.get("class")?.as_str()? {
        "TPV" => Some(Report::Tpv {
            device,
            fields: pick(&value, TPV_FIELDS),
        }),
        "SKY" => {
            let satellites = value.get("satellites")?.as_array()?;
            let mut fields = pick(&value, SKY_FIELDS);
            fields["satellites"] = Value::Array(
                satellites
                    .iter()
                    .map(|satellite| pick(satellite, SATELLITE_FIELDS))
                    .collect(),
            );
            Some(Report::Sky { device, fields })
        }
        _ => None,
    }
}

/// Lock the state, even one a panicking thread left poisoned: its
/// contents are only ever replaced whole, so they are still sound.
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep one report as the newest of its kind for its device.
fn apply(state: &mut State, report: Report, received: Instant) {
    match report {
        Report::Tpv { device, fields } => {
            state.devices.entry(device).or_default().tpv = Some((fields, received));
        }
        Report::Sky { device, fields } => {
            state.devices.entry(device).or_default().sky = Some((fields, received));
        }
    }
}

/// Watch gpsd at `address` for ever, keeping its newest reports, and
/// whether it is there.
fn read_gpsd(address: &str, state: &Mutex<State>) {
    loop {
        let why = match watch(address, state) {
            Ok(()) => "gpsd closed the connection".to_owned(),
            Err(e) => e.to_string(),
        };
        {
            let mut state = lock(state);
            state.up = false;
            state.down = Some(why);
        }
        thread::sleep(RECONNECT);
    }
}

/// One connection to gpsd, until it ends.
fn watch(address: &str, state: &Mutex<State>) -> io::Result<()> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(SILENT))?;
    stream.write_all(WATCH)?;
    {
        let mut state = lock(state);
        state.up = true;
        state.down = None;
    }
    for line in BufReader::new(stream).lines() {
        if let Some(report) = report(&line?) {
            apply(&mut lock(state), report, Instant::now());
        }
    }
    Ok(())
}

impl Live {
    /// The live reports from gpsd at `address`, read by a thread that
    /// lives as long as the server.  No address, no thread: the reports
    /// say so.
    pub(crate) fn new(address: Option<&str>) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        if let Some(address) = address {
            let (address, reader) = (address.to_owned(), Arc::clone(&state));
            thread::spawn(move || read_gpsd(&address, &reader));
        }
        Self {
            address: address.map(str::to_owned),
            state,
        }
    }

    /// The newest reports, as the page reads them: whether gpsd is
    /// configured and up, and each device's newest TPV and SKY with the
    /// seconds since each was received.
    pub(crate) fn snapshot(&self) -> Value {
        let Some(address) = &self.address else {
            return json!({ "configured": false, "address": null, "up": false, "down": null, "devices": [] });
        };
        let state = lock(&self.state);
        let devices: Vec<Value> = state
            .devices
            .iter()
            .map(|(name, device)| {
                json!({
                    "device": name,
                    "tpv": device.tpv.as_ref().map(|(fields, _)| fields),
                    "tpv_age": device.tpv.as_ref().map(|(_, at)| at.elapsed().as_secs_f64()),
                    "sky": device.sky.as_ref().map(|(fields, _)| fields),
                    "sky_age": device.sky.as_ref().map(|(_, at)| at.elapsed().as_secs_f64()),
                })
            })
            .collect();
        json!({
            "configured": true,
            "address": address,
            "up": state.up,
            "down": state.down,
            "devices": devices,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_without_a_port_gets_gpsds() {
        assert_eq!(address("localhost").as_deref(), Ok("localhost:2947"));
        assert_eq!(address("[::1]").as_deref(), Ok("[::1]:2947"));
        assert_eq!(address("192.0.2.1:9999").as_deref(), Ok("192.0.2.1:9999"));
        assert!(address("").is_err());
    }

    #[test]
    fn a_tpv_keeps_the_fix_and_the_position_only() {
        let line = r#"{"class":"TPV","device":"/dev/ttyS1","mode":3,"status":7,"lat":44.7654928,"lon":-68.8067281,"altMSL":47.275,"eph":0.776,"time":"2026-12-15T01:41:54.000Z","speed":0.0,"track":0.0}"#;
        let Some(Report::Tpv { device, fields }) = report(line) else {
            panic!("a TPV is a report")
        };
        assert_eq!(device, "/dev/ttyS1");
        assert_eq!(fields["mode"], 3);
        assert_eq!(fields["status"], 7);
        assert_eq!(fields["lat"], 44.7654928);
        assert!(fields.get("speed").is_none());
    }

    #[test]
    fn a_sky_listing_satellites_keeps_them_and_not_its_time() {
        let line = r#"{"class":"SKY","device":"/dev/ttyS1","time":"2019-04-09T01:41:54.000Z","pdop":1.37,"nSat":16,"uSat":12,"satellites":[{"PRN":3,"gnssid":0,"svid":3,"az":39.0,"el":6.0,"ss":28.0,"used":true,"health":1,"prRes":-2.0}]}"#;
        let Some(Report::Sky { fields, .. }) = report(line) else {
            panic!("a SKY listing satellites is a report")
        };
        assert_eq!(fields["pdop"], 1.37);
        assert_eq!(fields["uSat"], 12);
        assert!(fields.get("time").is_none());
        let satellite = &fields["satellites"][0];
        assert_eq!(satellite["PRN"], 3);
        assert_eq!(satellite["el"], 6.0);
        assert!(satellite.get("prRes").is_none());
    }

    #[test]
    fn a_sky_of_dilutions_alone_is_not_taken() {
        let line = r#"{"class":"SKY","device":"/dev/ttyS1","pdop":1.37,"hdop":0.75}"#;
        assert_eq!(report(line), None);
    }

    #[test]
    fn other_and_malformed_lines_are_not_taken() {
        assert_eq!(report(r#"{"class":"VERSION","release":"3.27.3"}"#), None);
        assert_eq!(report(r#"{"class":"TPV"}"#), None);
        assert_eq!(report("not json"), None);
    }

    #[test]
    fn the_newest_report_of_each_kind_replaces_the_last() {
        let mut state = State::default();
        let now = Instant::now();
        let first = report(r#"{"class":"TPV","device":"d","mode":2}"#).unwrap();
        let second = report(r#"{"class":"TPV","device":"d","mode":3}"#).unwrap();
        apply(&mut state, first, now);
        apply(&mut state, second, now);
        let tpv = state.devices["d"].tpv.as_ref().unwrap();
        assert_eq!(tpv.0["mode"], 3);
    }

    #[test]
    fn with_gpsd_unset_the_snapshot_says_so() {
        let live = Live::new(None);
        let snapshot = live.snapshot();
        assert_eq!(snapshot["configured"], false);
        assert_eq!(snapshot["devices"], json!([]));
    }

    #[test]
    fn a_device_snapshot_carries_its_fields_and_ages() {
        let live = Live {
            address: Some("localhost:2947".to_owned()),
            state: Arc::new(Mutex::new(State {
                up: true,
                down: None,
                devices: BTreeMap::new(),
            })),
        };
        let now = Instant::now();
        let tpv = report(r#"{"class":"TPV","device":"d","mode":3}"#).unwrap();
        apply(&mut lock(&live.state), tpv, now);
        let snapshot = live.snapshot();
        assert_eq!(snapshot["configured"], true);
        assert_eq!(snapshot["up"], true);
        assert_eq!(snapshot["devices"][0]["tpv"]["mode"], 3);
        assert!(snapshot["devices"][0]["tpv_age"].as_f64().is_some());
        assert_eq!(snapshot["devices"][0]["sky"], Value::Null);
    }
}
