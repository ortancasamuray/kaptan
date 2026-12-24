//! Hardware identity for the details dialog: processor, mainboard, memory modules, graphics cards.
//! Everything here is readable without root.

use super::command::exec;
use super::fsutil::{list_dir, read_lines, read_string};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn trimmed(p: impl AsRef<Path>) -> String {
    read_string(p).trim().to_string()
}

/// Number of CPUs in a kernel list such as "0-15,20".
fn cpu_list_len(s: &str) -> usize {
    s.trim()
        .split(',')
        .filter_map(|r| {
            let (a, b) = r.split_once('-').unwrap_or((r, r));
            Some(b.parse::<usize>().ok()?.checked_sub(a.parse().ok()?)? + 1)
        })
        .sum()
}

// ---------- processor ----------

/// `lscpu` fields by their English name; they don't change while running.
pub fn lscpu() -> &'static HashMap<String, String> {
    static INFO: OnceLock<HashMap<String, String>> = OnceLock::new();
    INFO.get_or_init(|| {
        exec("lscpu", &[])
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .filter(|(_, v)| !v.is_empty() && v != "-")
            .collect()
    })
}

pub fn microcode() -> String {
    read_lines("/proc/cpuinfo")
        .iter()
        .find(|l| l.starts_with("microcode"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default()
}

/// Threads on (performance, efficiency) cores of hybrid Intel processors.
pub fn hybrid_threads() -> Option<(usize, usize)> {
    let n = |f: &str| cpu_list_len(&read_string(format!("/sys/devices/{f}/cpus")));
    let (p, e) = (n("cpu_core"), n("cpu_atom"));
    (p > 0 && e > 0).then_some((p, e))
}

/// Base clock in MHz (Intel P-state and ACPI CPPC drivers).
pub fn base_clock_mhz() -> Option<f64> {
    let dir = "/sys/devices/system/cpu/cpu0";
    if let Ok(khz) = trimmed(format!("{dir}/cpufreq/base_frequency")).parse::<f64>() {
        return Some(khz / 1000.0);
    }
    trimmed(format!("{dir}/acpi_cppc/nominal_freq")).parse().ok().filter(|m| *m > 0.0)
}

/// (governor, driver)
pub fn cpufreq() -> (String, String) {
    let f = |n: &str| trimmed(format!("/sys/devices/system/cpu/cpu0/cpufreq/{n}"));
    (f("scaling_governor"), f("scaling_driver"))
}

/// Instruction sets worth showing, in the usual spelling.
pub fn instructions(flags: &str) -> String {
    const KNOWN: [(&str, &str); 21] = [
        ("mmx", "MMX"), ("sse", "SSE"), ("sse2", "SSE2"), ("pni", "SSE3"), ("ssse3", "SSSE3"), ("sse4_1", "SSE4.1"),
        ("sse4_2", "SSE4.2"), ("sse4a", "SSE4a"), ("avx", "AVX"), ("avx2", "AVX2"), ("avx512f", "AVX-512"),
        ("avx_vnni", "AVX-VNNI"), ("amx_tile", "AMX"), ("fma", "FMA3"), ("aes", "AES"), ("sha_ni", "SHA"),
        // ARM
        ("asimd", "NEON"), ("neon", "NEON"), ("sha2", "SHA2"), ("crc32", "CRC32"), ("sve", "SVE"),
    ];
    let have: Vec<&str> = flags.split_whitespace().collect();
    KNOWN.iter().filter(|(f, _)| have.contains(f)).map(|(_, n)| *n).collect::<Vec<_>>().join(", ")
}

// ---------- mainboard ----------

/// A DMI field ("board_name", ...), empty when missing or a vendor placeholder.
pub fn dmi(field: &str) -> String {
    real_value(&trimmed(format!("/sys/class/dmi/id/{field}")))
}

fn real_value(v: &str) -> String {
    let l = v.trim().to_lowercase();
    let filler = ["to be filled", "default string", "not specified", "unknown", "system manufacturer", "system product name", "none", "no dimm"];
    if filler.iter().any(|f| l.starts_with(f)) { String::new() } else { v.trim().to_string() }
}

// ---------- memory modules ----------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryModule {
    pub slot: String,
    /// 0 = empty slot
    pub size: u64,
    pub kind: String,
    pub form: String,
    pub speed: u64,
    /// Speed the module is running at
    pub configured_speed: u64,
    pub manufacturer: String,
    pub part: String,
    pub serial: String,
    pub rank: u64,
    pub ecc: bool,
}

#[derive(Clone, Debug, Default)]
pub struct MemoryBoard {
    pub modules: Vec<MemoryModule>,
    /// Most memory the board takes, in bytes
    pub max: u64,
}

/// Modules from the DMI table, which udev exports to normal users (systemd 248 and later).
pub fn memory_board() -> &'static MemoryBoard {
    static INFO: OnceLock<MemoryBoard> = OnceLock::new();
    INFO.get_or_init(|| parse_memory(&udev("/sys/class/dmi/id")))
}

/// udev properties of a device.
fn udev(path: &str) -> HashMap<String, String> {
    exec("udevadm", &["info", "--query=property", "--path", path])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.trim().to_string()))
        .collect()
}

fn parse_memory(p: &HashMap<String, String>) -> MemoryBoard {
    let num = |k: &str| p.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let slots = num("MEMORY_ARRAY_NUM_DEVICES").min(256);
    let modules = (0..slots)
        .map(|i| {
            let k = |f: &str| format!("MEMORY_DEVICE_{i}_{f}");
            let s = |f: &str| p.get(&k(f)).map(|v| real_value(v)).unwrap_or_default();
            let n = |f: &str| num(&k(f));
            MemoryModule {
                slot: s("LOCATOR"),
                size: n("SIZE"),
                kind: s("TYPE"),
                form: s("FORM_FACTOR"),
                speed: n("SPEED_MTS"),
                configured_speed: n("CONFIGURED_SPEED_MTS"),
                manufacturer: s("MANUFACTURER"),
                part: s("PART_NUMBER"),
                serial: s("SERIAL_NUMBER"),
                rank: n("RANK"),
                ecc: n("DATA_WIDTH") > 0 && n("TOTAL_WIDTH") > n("DATA_WIDTH"),
            }
        })
        .collect();
    MemoryBoard { modules, max: num("MEMORY_ARRAY_MAX_CAPACITY") }
}

// ---------- graphics cards ----------

#[derive(Clone, Debug, Default)]
pub struct GpuCard {
    pub name: String,
    pub vendor: String,
    pub pci: String,
    pub driver: String,
    /// In runtime suspend: reading its registers would wake it up
    pub asleep: bool,
    /// (current, highest) clock in MHz (Intel)
    pub clock: Option<(u64, u64)>,
    /// (used, total) bytes (AMD)
    pub vram: Option<(u64, u64)>,
    pub link: Option<Link>,
    /// "DP-1 (2560x1600)"
    pub monitors: Vec<String>,
    pub device: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub now: String,
    pub max: String,
}

/// PCIe link of a device directory: "PCIe 4.0 x8".
pub fn pcie_link(device: &Path) -> Option<Link> {
    let f = |n: &str| trimmed(device.join(n));
    let now = link_text(&f("current_link_speed"), &f("current_link_width"))?;
    let max = link_text(&f("max_link_speed"), &f("max_link_width")).unwrap_or_else(|| now.clone());
    Some(Link { now, max })
}

fn link_text(speed: &str, width: &str) -> Option<String> {
    let gen = match speed.split_whitespace().next()? {
        "2.5" => "1.0",
        "5.0" => "2.0",
        "8.0" => "3.0",
        "16.0" => "4.0",
        "32.0" => "5.0",
        "64.0" => "6.0",
        _ => return None,
    };
    let w: u32 = width.parse().ok().filter(|w| (1..=32).contains(w))?;
    Some(format!("PCIe {gen} x{w}"))
}

/// Every graphics card with a DRM driver.
pub fn gpus() -> Vec<GpuCard> {
    // Names from udev's hardware database: `lspci` would wake up a sleeping card.
    static NAMES: OnceLock<std::sync::Mutex<HashMap<PathBuf, HashMap<String, String>>>> = OnceLock::new();
    let entries = list_dir("/sys/class/drm", false);
    let file_name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    entries
        .iter()
        .filter(|c| file_name(c).starts_with("card") && !file_name(c).contains('-'))
        .filter_map(|card| {
            let device = card.join("device").canonicalize().ok()?;
            let props = {
                let mut names = NAMES.get_or_init(Default::default).lock().ok()?;
                names.entry(device.clone()).or_insert_with(|| udev(&device.to_string_lossy())).clone()
            };
            let p = |k: &str| props.get(k).cloned().unwrap_or_default();
            let driver = device.join("driver").canonicalize().map(|d| file_name(&d)).unwrap_or_default();
            let num = |f: PathBuf| trimmed(f).parse::<u64>().ok();
            let asleep = trimmed(device.join("power/runtime_status")) == "suspended";
            let prefix = format!("{}-", file_name(card));
            let monitors = entries
                .iter()
                .filter(|e| file_name(e).starts_with(&prefix) && trimmed(e.join("status")) == "connected")
                .map(|e| {
                    let port = file_name(e)[prefix.len()..].to_string();
                    match read_lines(e.join("modes")).first() {
                        Some(m) => format!("{port} ({m})"),
                        None => port,
                    }
                })
                .collect();
            let name = p("ID_MODEL_FROM_DATABASE");
            Some(GpuCard {
                name: if name.is_empty() { driver.clone() } else { name },
                vendor: p("ID_VENDOR_FROM_DATABASE"),
                pci: p("PCI_SLOT_NAME"),
                driver,
                asleep,
                clock: num(card.join("gt_cur_freq_mhz")).zip(num(card.join("gt_max_freq_mhz"))),
                vram: num(device.join("mem_info_vram_used")).zip(num(device.join("mem_info_vram_total"))),
                link: if asleep { None } else { pcie_link(&device) },
                monitors,
                device,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_parsers() {
        assert_eq!(cpu_list_len("0-15\n"), 16);
        assert_eq!(cpu_list_len("0-3,8,10-11"), 7);
        assert_eq!(cpu_list_len(""), 0);
        assert_eq!(link_text("16.0 GT/s PCIe", "8").as_deref(), Some("PCIe 4.0 x8"));
        assert_eq!(link_text("Unknown", "0"), None);
        assert_eq!(instructions("fpu sse sse2 pni avx2 aes"), "SSE, SSE2, SSE3, AVX2, AES");
        assert_eq!(real_value("To Be Filled By O.E.M."), "");
    }

    #[test]
    fn memory_modules() {
        let p: HashMap<String, String> = "MEMORY_ARRAY_NUM_DEVICES=2\nMEMORY_ARRAY_MAX_CAPACITY=68719476736\n\
            MEMORY_DEVICE_0_PRESENT=0\nMEMORY_DEVICE_0_LOCATOR=DIMM0\nMEMORY_DEVICE_0_MANUFACTURER=Unknown\n\
            MEMORY_DEVICE_1_SIZE=17179869184\nMEMORY_DEVICE_1_TYPE=DDR5\nMEMORY_DEVICE_1_TOTAL_WIDTH=72\n\
            MEMORY_DEVICE_1_DATA_WIDTH=64\nMEMORY_DEVICE_1_SPEED_MTS=4800\nMEMORY_DEVICE_1_PART_NUMBER=HMCG78MEBSA092N"
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.to_string()))
            .collect();
        let b = parse_memory(&p);
        assert_eq!((b.modules.len(), b.max), (2, 64 << 30));
        assert_eq!((b.modules[0].size, b.modules[0].manufacturer.as_str()), (0, ""));
        assert_eq!((b.modules[1].size, b.modules[1].ecc, b.modules[1].speed), (16 << 30, true, 4800));
    }
}
