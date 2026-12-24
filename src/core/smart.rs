//! Disk health (SMART). Read from udisks2 without a password when it knows the disk (SATA and
//! NVMe); `smartctl` through pkexec covers the rest, e.g. most disks in USB enclosures.

use super::command::exec;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Smart {
    /// The drive's own verdict
    pub passed: Option<bool>,
    pub power_on_hours: Option<u64>,
    pub power_cycles: Option<u64>,
    /// °C
    pub temp: Option<f64>,
    /// Remaining rated endurance of an SSD in percent
    pub life_left: Option<i64>,
    /// Hard disks report no endurance. This is the lowest of the maker's own scores for hours in
    /// use, starts and head loads, which count down from 100: an estimate, not a measurement.
    pub wear_score: Option<i64>,
    pub written: Option<u64>,
    pub read: Option<u64>,
    /// Sectors (hard disks and SATA SSDs)
    pub reallocated: Option<u64>,
    pub pending: Option<u64>,
    pub uncorrectable: Option<u64>,
    // NVMe
    pub media_errors: Option<u64>,
    pub unsafe_shutdowns: Option<u64>,
    /// (available, threshold) in percent
    pub spare: Option<(i64, i64)>,
    pub critical_warning: bool,
    /// Minutes spent above the critical temperature
    pub overheated_min: Option<u64>,
    // Identity, when the source has it
    pub rpm: Option<u64>,
    pub serial: String,
    pub firmware: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Health {
    Unknown,
    Good,
    Caution,
    Failing,
}

impl Smart {
    pub fn health(&self) -> Health {
        let spare_low = self.spare.is_some_and(|(have, min)| have < min);
        if self.passed == Some(false) || self.critical_warning || spare_low {
            return Health::Failing;
        }
        let bad = [self.reallocated, self.pending, self.uncorrectable, self.media_errors];
        if bad.iter().flatten().any(|n| *n > 0) || self.life_left.is_some_and(|l| l <= 10) {
            return Health::Caution;
        }
        if self.passed.is_some() { Health::Good } else { Health::Unknown }
    }

    fn apply_attrs(&mut self, attrs: &[Attr]) {
        let raw = |id: u64| attrs.iter().find(|a| a.id == id).map(|a| a.raw);
        self.reallocated = raw(5);
        self.pending = raw(197);
        self.uncorrectable = raw(198);
        self.power_cycles = self.power_cycles.or(raw(12));
        // Vendors reuse attribute numbers, so the wear indicators are matched by name.
        const LIFE: [&str; 4] = ["percent-lifetime-remain", "ssd-life-left", "media-wearout-indicator", "wear-leveling-count"];
        self.life_left = LIFE
            .iter()
            .find_map(|n| attrs.iter().find(|a| a.name == *n))
            .map(|a| a.value)
            .filter(|v| (0..=100).contains(v));
        // start/stop count, power-on hours, power cycles, load cycles
        let score = |id: u64| attrs.iter().find(|a| a.id == id).map(|a| a.value).filter(|v| (1..=100).contains(v));
        // Some makers never lower the hours score; the rest take about a point per 400-900 hours.
        let counts_hours = |s: &i64| *s < 100 || self.power_on_hours.is_some_and(|h| h < 1000);
        self.wear_score = score(9)
            .filter(counts_hours)
            .map(|hours| [4, 12, 193].into_iter().filter_map(score).fold(hours, i64::min));
    }
}

/// One ATA attribute; the name is lower case with dashes.
struct Attr {
    id: u64,
    name: String,
    value: i64,
    raw: u64,
}

fn attr_name(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_lowercase().replace('_', "-")
}

// ---------- udisks2 ----------

const UDISKS: &str = "org.freedesktop.UDisks2";

fn busctl(path: &str, iface: &str, method: &str, args: &[&str]) -> Option<Value> {
    let mut a = vec!["--system", "--json=short", "--timeout=5", "call", UDISKS, path, iface, method];
    a.extend_from_slice(args);
    let mut v: Value = serde_json::from_str(&exec("busctl", &a).ok()?).ok()?;
    Some(v["data"][0].take())
}

/// SMART data of every disk udisks2 can read, by kernel name ("sda"). Blocking.
pub fn udisks() -> HashMap<String, Smart> {
    let mut out = HashMap::new();
    let Some(objs) = busctl("/org/freedesktop/UDisks2", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", &[]) else {
        return out;
    };
    for (path, ifaces) in objs.as_object().into_iter().flatten() {
        // whole disks only: partitions have the same Drive
        let block = &ifaces["org.freedesktop.UDisks2.Block"];
        if block.is_null() || !ifaces["org.freedesktop.UDisks2.Partition"].is_null() {
            continue;
        }
        let Some(name) = path.rsplit('/').next() else { continue };
        let Some(drive_path) = block["Drive"]["data"].as_str().filter(|d| *d != "/") else { continue };
        let drive = &objs[drive_path];
        let nvme = &drive["org.freedesktop.UDisks2.NVMe.Controller"];
        let ata = &drive["org.freedesktop.UDisks2.Drive.Ata"];
        let smart = if !nvme.is_null() {
            let attrs = busctl(drive_path, "org.freedesktop.UDisks2.NVMe.Controller", "SmartGetAttributes", &["a{sv}", "0"]);
            udisks_nvme(nvme, &attrs.unwrap_or_default())
        } else if !ata.is_null() {
            let attrs = busctl(drive_path, "org.freedesktop.UDisks2.Drive.Ata", "SmartGetAttributes", &["a{sv}", "0"]);
            udisks_ata(ata, &attrs.unwrap_or_default())
        } else {
            None
        };
        if let Some(mut s) = smart {
            let d = &drive["org.freedesktop.UDisks2.Drive"];
            s.serial = d["Serial"]["data"].as_str().unwrap_or_default().trim().into();
            s.firmware = d["Revision"]["data"].as_str().unwrap_or_default().trim().into();
            s.rpm = d["RotationRate"]["data"].as_u64().filter(|r| *r > 1);
            out.insert(name.to_string(), s);
        }
    }
    out
}

fn kelvin(v: &Value) -> Option<f64> {
    v.as_f64().filter(|k| *k > 0.0).map(|k| k - 273.15)
}

fn udisks_nvme(p: &Value, attrs: &Value) -> Option<Smart> {
    if p["SmartUpdated"]["data"].as_u64().unwrap_or(0) == 0 {
        return None; // never read
    }
    let n = |k: &str| attrs[k]["data"].as_u64();
    let warning = p["SmartCriticalWarning"]["data"].as_array().is_some_and(|w| !w.is_empty());
    Some(Smart {
        passed: Some(!warning),
        critical_warning: warning,
        power_on_hours: p["SmartPowerOnHours"]["data"].as_u64(),
        temp: kelvin(&p["SmartTemperature"]["data"]),
        power_cycles: n("power_cycles"),
        life_left: n("percent_used").map(|u| 100 - u.min(100) as i64),
        written: n("total_data_written"),
        read: n("total_data_read"),
        media_errors: n("media_errors"),
        unsafe_shutdowns: n("unsafe_shutdowns"),
        spare: n("avail_spare").zip(n("spare_thresh")).map(|(a, t)| (a as i64, t as i64)),
        overheated_min: n("critical_temp_time"),
        ..Default::default()
    })
}

fn udisks_ata(p: &Value, attrs: &Value) -> Option<Smart> {
    if p["SmartUpdated"]["data"].as_u64().unwrap_or(0) == 0 {
        return None; // not supported, disabled or never read
    }
    let mut s = Smart {
        passed: p["SmartFailing"]["data"].as_bool().map(|f| !f),
        power_on_hours: p["SmartPowerOnSeconds"]["data"].as_u64().filter(|s| *s > 0).map(|s| s / 3600),
        temp: kelvin(&p["SmartTemperature"]["data"]),
        ..Default::default()
    };
    // (id, name, flags, value, worst, threshold, pretty, pretty_unit, expansion)
    let list: Vec<Attr> = attrs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| Some(Attr { id: a[0].as_u64()?, name: attr_name(&a[1]), value: a[3].as_i64()?, raw: a[6].as_u64()? }))
        .collect();
    s.apply_attrs(&list);
    Some(s)
}

// ---------- smartctl ----------

/// /usr/sbin is not in the PATH of a normal user on Debian.
fn smartctl_path() -> Option<&'static str> {
    ["/usr/sbin/smartctl", "/usr/bin/smartctl", "/sbin/smartctl"].into_iter().find(|p| Path::new(p).exists())
}

pub fn has_smartctl() -> bool {
    smartctl_path().is_some()
}

/// $1: smartctl, $2: device. Some USB bridges only pass the 12-byte form of the SMART commands,
/// while smartctl tries the 16-byte one; bit 1 of its exit code says the disk did not answer.
/// Both attempts run in one shell so that the password is asked once.
const READ_SCRIPT: &str = r#"out=$("$1" --json --all "$2"); code=$?
if [ $((code & 2)) -ne 0 ]; then
  retry=$("$1" -d sat,12 --json --all "$2"); code=$?
  [ $((code & 3)) -eq 0 ] && out=$retry
fi
printf '%s\n' "$out""#;

/// Read a disk ("sda") with `pkexec smartctl` (password prompt). Blocking.
pub fn smartctl(name: &str) -> Result<Smart, String> {
    let bin = smartctl_path().ok_or("smartctl not found")?;
    // The exit code is a bit mask that is also set for worn disks: judge by the output.
    parse_smartctl(&exec("pkexec", &["/bin/sh", "-c", READ_SCRIPT, "sh", bin, &format!("/dev/{name}")])?)
}

/// Err("") when there is no output (password prompt dismissed) or no reason was given.
fn parse_smartctl(json: &str) -> Result<Smart, String> {
    let v: Value = serde_json::from_str(json).map_err(|_| String::new())?;
    let n = |x: &Value| x.as_u64();
    let mut s = Smart {
        passed: v["smart_status"]["passed"].as_bool(),
        power_on_hours: n(&v["power_on_time"]["hours"]),
        power_cycles: n(&v["power_cycle_count"]),
        temp: v["temperature"]["current"].as_f64().filter(|t| *t > 0.0),
        rpm: n(&v["rotation_rate"]).filter(|r| *r > 1),
        serial: v["serial_number"].as_str().unwrap_or_default().into(),
        firmware: v["firmware_version"].as_str().unwrap_or_default().into(),
        ..Default::default()
    };
    let nvme = &v["nvme_smart_health_information_log"];
    if !nvme.is_null() {
        let unit = |k: &str| n(&nvme[k]).map(|u| u.saturating_mul(512_000));
        s.critical_warning = n(&nvme["critical_warning"]).unwrap_or(0) != 0;
        s.life_left = n(&nvme["percentage_used"]).map(|u| 100 - u.min(100) as i64);
        s.written = unit("data_units_written");
        s.read = unit("data_units_read");
        s.media_errors = n(&nvme["media_errors"]);
        s.unsafe_shutdowns = n(&nvme["unsafe_shutdowns"]);
        s.spare = n(&nvme["available_spare"]).zip(n(&nvme["available_spare_threshold"])).map(|(a, t)| (a as i64, t as i64));
        s.overheated_min = n(&nvme["critical_comp_time"]);
    }
    if let Some(table) = v["ata_smart_attributes"]["table"].as_array() {
        let list: Vec<Attr> = table
            .iter()
            .filter_map(|a| Some(Attr { id: n(&a["id"])?, name: attr_name(&a["name"]), value: a["value"].as_i64()?, raw: n(&a["raw"]["value"])? }))
            .collect();
        s.apply_attrs(&list);
        let block = n(&v["logical_block_size"]).unwrap_or(512);
        let lbas = |name: &str| list.iter().find(|a| a.name == name).map(|a| a.raw.saturating_mul(block));
        s.written = lbas("total-lbas-written");
        s.read = lbas("total-lbas-read");
    }
    if s.passed.is_none() && s.power_on_hours.is_none() {
        let msg = v["smartctl"]["messages"].as_array().into_iter().flatten().filter_map(|m| m["string"].as_str()).collect::<Vec<_>>().join("\n");
        return Err(msg);
    }
    Ok(s)
}

// ---------- both ----------

/// Results of `smartctl`, kept until Kaptan quits so the password is asked once per disk.
/// Keyed by name and serial: another USB disk may get the same name.
static READ: Mutex<Vec<(String, String, Smart)>> = Mutex::new(Vec::new());

pub fn remember(name: &str, serial: &str, s: Smart) {
    if let Ok(mut r) = READ.lock() {
        r.retain(|(n, ..)| n != name);
        r.push((name.into(), serial.into(), s));
    }
}

pub fn remembered(name: &str, serial: &str) -> Option<Smart> {
    READ.lock().ok()?.iter().find(|(n, s, _)| n == name && s == serial).map(|(.., s)| s.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smartctl_hdd() {
        let j = r#"{"smartctl":{"exit_status":0},"serial_number":"338HFJZXS","firmware_version":"AX001U","rotation_rate":5400,
          "logical_block_size":512,"smart_status":{"passed":true},"power_on_time":{"hours":12345},"power_cycle_count":900,
          "temperature":{"current":34},"ata_smart_attributes":{"table":[
            {"id":5,"name":"Reallocated_Sector_Ct","value":100,"raw":{"value":0}},
            {"id":197,"name":"Current_Pending_Sector","value":100,"raw":{"value":8}},
            {"id":198,"name":"Offline_Uncorrectable","value":100,"raw":{"value":0}}]}}"#;
        let mut s = parse_smartctl(j).unwrap();
        assert_eq!((s.power_on_hours, s.power_cycles, s.rpm), (Some(12345), Some(900), Some(5400)));
        assert_eq!((s.pending, s.life_left), (Some(8), None));
        assert_eq!(s.health(), Health::Caution);
        s.pending = Some(0);
        assert_eq!(s.health(), Health::Good);
        s.passed = Some(false);
        assert_eq!(s.health(), Health::Failing);
    }

    #[test]
    fn hdd_wear_score() {
        let read = |hours: u64, score: i64| {
            let j = format!(r#"{{"smart_status":{{"passed":true}},"power_on_time":{{"hours":{hours}}},"ata_smart_attributes":{{"table":[
                {{"id":9,"name":"Power_On_Hours","value":{score},"raw":{{"value":{hours}}}}},
                {{"id":193,"name":"Load_Cycle_Count","value":99,"raw":{{"value":18767}}}}]}}}}"#);
            parse_smartctl(&j).unwrap().wear_score
        };
        assert_eq!(read(5319, 87), Some(87));
        assert_eq!(read(200, 100), Some(99), "a load cycle score can be the lowest");
        assert_eq!(read(30000, 100), None, "the maker does not count hours");
        assert_eq!(read(30000, 200), None, "another scale");
    }

    #[test]
    fn smartctl_sata_ssd() {
        let j = r#"{"smart_status":{"passed":true},"logical_block_size":512,"ata_smart_attributes":{"table":[
            {"id":177,"name":"Wear_Leveling_Count","value":93,"raw":{"value":120}},
            {"id":241,"name":"Total_LBAs_Written","value":99,"raw":{"value":2000}}]}}"#;
        let s = parse_smartctl(j).unwrap();
        assert_eq!((s.life_left, s.written), (Some(93), Some(1_024_000)));
        assert_eq!(s.health(), Health::Good);
    }

    /// Verbatim 18a5:0408 bridge: only `-d sat,12` works, the default ends with exit code 2.
    #[test]
    fn retries_with_12_byte_commands() {
        use std::os::unix::fs::PermissionsExt;
        let fake = std::env::temp_dir().join(format!("kaptan-fake-smartctl-{}", std::process::id()));
        let run = |body: &str| {
            std::fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            exec("/bin/sh", &["-c", READ_SCRIPT, "sh", fake.to_str().unwrap(), "/dev/sdx"]).unwrap()
        };
        let good = r#"{"smart_status":{"passed":true},"power_on_time":{"hours":5319},"power_cycle_count":3482,"temperature":{"current":28}}"#;
        let silent = r#"{"smartctl":{"exit_status":2},"device":{"name":"/dev/sdx"}}"#;

        let bridge = run(&format!("if [ \"$1 $2\" = \"-d sat,12\" ]; then echo '{good}'; exit 4; fi; echo '{silent}'; exit 2"));
        assert_eq!(parse_smartctl(&bridge).unwrap().power_on_hours, Some(5319));
        // a worn disk also exits with a code, but needs no retry
        let direct = run(&format!("[ \"$1\" = -d ] && exit 1; echo '{good}'; exit 64"));
        assert!(parse_smartctl(&direct).is_ok());
        let dead = run(&format!("echo '{silent}'; exit 2"));
        assert_eq!(parse_smartctl(&dead).unwrap_err(), "");
        std::fs::remove_file(&fake).unwrap();
    }

    #[test]
    fn smartctl_errors() {
        assert_eq!(parse_smartctl("").unwrap_err(), "");
        let j = r#"{"smartctl":{"messages":[{"string":"/dev/sda: Unknown USB bridge","severity":"error"}],"exit_status":1}}"#;
        assert_eq!(parse_smartctl(j).unwrap_err(), "/dev/sda: Unknown USB bridge");
    }

    #[test]
    fn udisks_values() {
        let p: Value = serde_json::from_str(r#"{"SmartUpdated":{"data":1798138268},"SmartCriticalWarning":{"data":[]},
            "SmartPowerOnHours":{"data":9439},"SmartTemperature":{"data":313}}"#).unwrap();
        let a: Value = serde_json::from_str(r#"{"avail_spare":{"data":100},"spare_thresh":{"data":5},"percent_used":{"data":20},
            "total_data_written":{"data":29630594560000},"power_cycles":{"data":1255},"media_errors":{"data":0}}"#).unwrap();
        let s = udisks_nvme(&p, &a).unwrap();
        assert_eq!((s.power_on_hours, s.life_left, s.spare), (Some(9439), Some(80), Some((100, 5))));
        assert_eq!(s.temp.unwrap().round(), 40.0);
        assert_eq!(s.health(), Health::Good);

        let p: Value = serde_json::from_str(r#"{"SmartUpdated":{"data":1},"SmartFailing":{"data":false},"SmartPowerOnSeconds":{"data":7200},"SmartTemperature":{"data":0.0}}"#).unwrap();
        let a: Value = serde_json::from_str(r#"[[5,"reallocated-sector-count",51,100,100,10,3,3,{}],[12,"power-cycle-count",50,99,99,0,77,1,{}]]"#).unwrap();
        let s = udisks_ata(&p, &a).unwrap();
        assert_eq!((s.power_on_hours, s.power_cycles, s.reallocated, s.temp), (Some(2), Some(77), Some(3), None));
        assert_eq!(s.health(), Health::Caution);
    }
}
