//! Hardware details dialog opened from the dashboard gauges (processor, memory, disks, graphics).

use super::{model, spawn};
use crate::core::blockdev::BlockDisk;
use crate::core::smart::{Health, Smart};
use crate::core::{blockdev, cpu, format, gpu, hardware, memory, smart, temps};
use crate::i18n::{tr, trf};
use crate::{AppWindow, Dashboard, HwRow, HwSection};
use slint::ComponentHandle;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Colour of a value
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Level {
    #[default]
    Plain,
    Good,
    Caution,
    Bad,
}

/// Plain copies of the Slint structs: models can't be built on a worker thread.
#[derive(Default)]
struct Section {
    title: String,
    subtitle: String,
    note: String,
    /// Disk whose SMART data needs a password ("sda")
    smart_dev: String,
    rows: Vec<(String, String, Level)>,
}

impl Section {
    fn new(title: impl Into<String>) -> Self {
        Self { title: title.into(), ..Default::default() }
    }

    /// Adds a row unless the value is empty.
    fn row(&mut self, label: String, value: impl Into<String>) {
        self.level(label, value, Level::Plain);
    }

    fn level(&mut self, label: String, value: impl Into<String>, level: Level) {
        let value = value.into();
        if !value.is_empty() {
            self.rows.push((label, value, level));
        }
    }

    fn opt<T>(&mut self, label: String, value: Option<T>, text: impl Fn(T) -> String) {
        self.row(label, value.map(text).unwrap_or_default());
    }
}

pub fn setup(ui: &AppWindow) {
    let g = ui.global::<Dashboard>();

    let weak = ui.as_weak();
    g.on_open_hw(move |tab| {
        let Some(ui) = weak.upgrade() else { return };
        let g = ui.global::<Dashboard>();
        g.set_hw_tab(tab);
        g.set_hw_sections(model(vec![]));
        g.set_hw_loading(true);
        g.set_hw_open(true);
        load(&ui);
    });

    let weak = ui.as_weak();
    g.on_refresh_hw(move || {
        // one request at a time; the next tick tries again
        if !BUSY.swap(true, Ordering::SeqCst) {
            match weak.upgrade() {
                Some(ui) => load(&ui),
                None => BUSY.store(false, Ordering::SeqCst),
            }
        }
    });

    let weak = ui.as_weak();
    g.on_read_smart(move |dev| {
        let Some(ui) = weak.upgrade() else { return };
        ui.global::<Dashboard>().set_hw_smart_busy(true);
        ui.global::<Dashboard>().set_hw_message("".into());
        spawn(&ui, move || read_smart(&dev), |ui, result| {
            let g = ui.global::<Dashboard>();
            g.set_hw_smart_busy(false);
            match result {
                Ok(()) => load(&ui),
                Err(e) => g.set_hw_message(e.into()),
            }
        });
    });
}

static BUSY: AtomicBool = AtomicBool::new(false);

fn load(ui: &AppWindow) {
    let tab = ui.global::<Dashboard>().get_hw_tab();
    let wanted = tab.clone();
    spawn(
        ui,
        move || match tab.as_str() {
            "cpu" => cpu_sections(),
            "memory" => memory_sections(),
            "disk" => disk_sections(),
            _ => gpu_sections(),
        },
        move |ui, sections| {
            BUSY.store(false, Ordering::SeqCst);
            let g = ui.global::<Dashboard>();
            if g.get_hw_tab() != wanted {
                return; // another tab was opened meanwhile
            }
            g.set_hw_loading(false);
            let to_row = |(label, value, level): (String, String, Level)| HwRow { label: label.into(), value: value.into(), level: level as i32 };
            g.set_hw_sections(model(
                sections
                    .into_iter()
                    .map(|s| HwSection {
                        title: s.title.into(),
                        subtitle: s.subtitle.into(),
                        note: s.note.into(),
                        smart_dev: s.smart_dev.into(),
                        rows: model(s.rows.into_iter().map(to_row).collect()),
                    })
                    .collect(),
            ));
        },
    );
}

fn temp_row(s: &mut Section, temp: Option<f64>, zones: temps::Zones) {
    if let Some(t) = temp {
        let level = [Level::Good, Level::Caution, Level::Bad][zones.level(t) as usize];
        s.level(tr("Temperature"), temps::format(t), level);
    }
}

fn mhz(v: f64) -> String {
    if v >= 1000.0 { format!("{:.2} GHz", v / 1000.0) } else { format!("{v:.0} MHz") }
}

// ---------- processor ----------

fn cpu_sections() -> Vec<Section> {
    let info = hardware::lscpu();
    let f = |k: &str| info.get(k).cloned().unwrap_or_default();
    let clock = |k: &str| f(k).replace(',', ".").parse::<f64>().ok().filter(|m| *m > 0.0);

    let mut s = Section::new(f("Model name"));
    if s.title.is_empty() {
        s.title = tr("Processor");
    }
    s.row(tr("Manufacturer"), match f("Vendor ID").as_str() {
        "GenuineIntel" => "Intel".into(),
        "AuthenticAMD" => "AMD".into(),
        v => v.to_string(),
    });
    s.row(tr("Architecture"), f("Architecture"));
    s.row(tr("Cores / Threads"), format!("{} / {}", cpu::physical_core_count(), cpu::core_count()));
    if let Some((p, e)) = hardware::hybrid_threads() {
        s.row(tr("Hybrid design"), trf("{} performance threads, {} efficiency threads", &[&p, &e]));
    }
    s.row(tr("Sockets"), f("Socket(s)"));
    let id = [f("CPU family"), f("Model"), f("Stepping")];
    if id.iter().all(|v| !v.is_empty()) {
        s.row(tr("Family / Model / Stepping"), id.join(" / "));
    }
    s.row(tr("Microcode"), hardware::microcode());
    s.row(tr("Virtualization"), f("Virtualization"));
    let flags = if f("Flags").is_empty() { f("Features") } else { f("Flags") };
    s.row(tr("Instruction sets"), hardware::instructions(&flags));

    let mut c = Section::new(tr("Clock and temperature"));
    c.opt(tr("Current clock (average)"), Some(cpu::avg_clock_mhz()).filter(|m| *m > 0.0), mhz);
    c.opt(tr("Base clock"), hardware::base_clock_mhz(), mhz);
    c.opt(tr("Highest clock"), clock("CPU max MHz"), mhz);
    c.opt(tr("Lowest clock"), clock("CPU min MHz"), mhz);
    let (governor, driver) = hardware::cpufreq();
    c.row(tr("Power profile"), if driver.is_empty() { governor } else { format!("{governor} ({driver})") });
    temp_row(&mut c, temps::cpu(), temps::CPU_ZONES);
    c.row(tr("Load average (1 / 5 / 15 min)"), cpu::load_avgs().map(|l| format!("{l:.2}")).join(" / "));

    let mut k = Section::new(tr("Cache"));
    for (key, label) in [("L1d cache", tr("L1 data")), ("L1i cache", tr("L1 instructions")), ("L2 cache", "L2".into()), ("L3 cache", "L3".into())] {
        // "32 MiB (12 instances)" -> "32 MiB (12x)"
        k.row(label, f(key).replace(" instances)", "x)").replace(" (1 instance)", ""));
    }

    let mut b = Section::new(tr("Mainboard"));
    b.row(tr("Computer"), [hardware::dmi("sys_vendor"), hardware::dmi("product_name")].join(" ").trim());
    b.row(tr("Manufacturer"), hardware::dmi("board_vendor"));
    b.row(tr("Model"), hardware::dmi("board_name"));
    let bios = [hardware::dmi("bios_vendor"), hardware::dmi("bios_version")].join(" ");
    b.row(tr("BIOS"), bios.trim());
    b.row(tr("BIOS date"), hardware::dmi("bios_date"));

    [s, c, k, b].into_iter().filter(|s| !s.rows.is_empty()).collect()
}

// ---------- memory ----------

fn memory_sections() -> Vec<Section> {
    let m = memory::read();
    let board = hardware::memory_board();
    let fitted = board.modules.iter().filter(|m| m.size > 0).count();

    let mut s = Section::new(tr("Memory"));
    let installed: u64 = board.modules.iter().map(|m| m.size).sum();
    if installed > 0 {
        s.row(tr("Installed"), format::bytes(installed));
    }
    s.row(tr("Usable"), format::bytes(m.mem_total));
    s.row(tr("In use"), format::bytes(m.mem_used));
    s.row(tr("Available"), format::bytes(m.mem_available));
    s.row(tr("Cache"), format::bytes(m.cached));
    s.row(tr("Swap"), if m.swap_total > 0 { format!("{} / {}", format::bytes(m.swap_used), format::bytes(m.swap_total)) } else { tr("None") });
    if fitted > 0 {
        s.row(tr("Slots in use"), format!("{} / {}", fitted, board.modules.len()));
        if board.max > 0 {
            s.row(tr("Most the board supports"), format::bytes(board.max));
        }
    } else {
        s.note = tr("The system does not report the memory modules.");
    }

    let mut out = vec![s];
    for (i, d) in board.modules.iter().enumerate().filter(|_| fitted > 0) {
        let mut s = Section::new(trf("Slot {}", &[&(i + 1)]));
        s.subtitle = d.slot.clone();
        if d.size == 0 {
            s.note = tr("Empty");
            out.push(s);
            continue;
        }
        let mts = |v: u64| if v > 0 { format!("{v} MT/s") } else { String::new() };
        s.row(tr("Size"), format::bytes(d.size));
        s.row(tr("Type"), format!("{} {}", d.kind, d.form).trim());
        s.row(tr("Speed"), mts(d.speed));
        if d.configured_speed != d.speed {
            s.row(tr("Running at"), mts(d.configured_speed));
        }
        s.row(tr("Manufacturer"), d.manufacturer.clone());
        s.row(tr("Part number"), d.part.clone());
        s.row(tr("Serial number"), d.serial.clone());
        s.opt(tr("Ranks"), Some(d.rank).filter(|r| *r > 0), |r| r.to_string());
        s.row("ECC".into(), if d.ecc { tr("Yes") } else { tr("No") });
        out.push(s);
    }
    out
}

// ---------- disks ----------

/// What is known about a disk: udisks2's data, or an earlier `smartctl` reading.
pub fn find_smart(d: &BlockDisk, known: &std::collections::HashMap<String, Smart>) -> Option<Smart> {
    smart::remembered(&d.name, &d.serial).or_else(|| known.get(&d.name).cloned())
}

pub fn health_text(h: Health) -> (String, Level) {
    match h {
        Health::Good => (tr("Good"), Level::Good),
        Health::Caution => (tr("Caution"), Level::Caution),
        Health::Failing => (tr("Failing: back up your data"), Level::Bad),
        Health::Unknown => (tr("Unknown"), Level::Plain),
    }
}

pub fn hours_text(h: u64) -> String {
    trf("{} hours ({} days)", &[&h, &(h / 24)])
}

fn read_smart(dev: &str) -> Result<(), String> {
    if !smart::has_smartctl() {
        return Err(tr("Install the smartmontools package to read this disk."));
    }
    let serial = blockdev::list().into_iter().find(|d| d.name == dev).map(|d| d.serial).unwrap_or_default();
    let s = smart::smartctl(dev).map_err(|e| if e.is_empty() { tr("The disk's health data could not be read.") } else { e })?;
    smart::remember(dev, &serial, s);
    Ok(())
}

fn disk_sections() -> Vec<Section> {
    let known = smart::udisks();
    blockdev::list().iter().map(|d| disk_section(d, find_smart(d, &known))).collect()
}

fn disk_section(d: &BlockDisk, info: Option<Smart>) -> Section {
    let mut s = Section::new(if d.model.is_empty() { d.name.clone() } else { d.model.clone() });
    s.subtitle = format!("/dev/{} · {}", d.name, d.kind);
    let sm = info.clone().unwrap_or_default();

    if info.is_some() {
        let (text, level) = health_text(sm.health());
        s.level(tr("Health"), text, level);
        if let Some(l) = sm.life_left {
            s.level(tr("Remaining life"), format!("{l}%"), if l <= 10 { Level::Caution } else { Level::Good });
        }
        if sm.life_left.is_none() && (sm.rpm.is_some() || d.kind == "HDD") {
            match sm.wear_score {
                Some(l) => {
                    s.level(tr("Remaining life (estimate)"), format!("{l}%"), if l <= 10 { Level::Caution } else { Level::Good });
                    s.note = tr("Hard disks do not report their remaining life. The estimate uses the maker's scores for hours in use and head loads; it does not predict a sudden failure.");
                }
                None => s.row(tr("Remaining life"), tr("Not reported by this disk")),
            }
        }
        s.opt(tr("Time in use"), sm.power_on_hours, hours_text);
        s.opt(tr("Times switched on"), sm.power_cycles, |n| n.to_string());
        // Rated maximum is about 60 °C for hard disks, 70 °C and up for SSDs.
        let zones = if d.kind == "NVMe SSD" { temps::Zones { warm: 60.0, hot: 75.0 } } else { temps::Zones { warm: 50.0, hot: 60.0 } };
        temp_row(&mut s, sm.temp, zones);
    } else {
        s.smart_dev = d.name.clone();
        s.note = tr("Reading the health and hours of this disk needs the administrator password.");
    }

    s.row(tr("Serial number"), if sm.serial.is_empty() { d.serial.clone() } else { sm.serial.clone() });
    s.row(tr("Firmware"), if sm.firmware.is_empty() { d.firmware.clone() } else { sm.firmware.clone() });
    s.row(tr("Size"), format::bytes(d.size));
    s.opt(tr("Rotation speed"), sm.rpm, |r| format!("{r} RPM"));
    if d.kind == "NVMe SSD" {
        // block device -> controller -> PCI device
        link_row(&mut s, hardware::pcie_link(Path::new(&format!("/sys/block/{}/device/device", d.name))));
    }
    s.opt(tr("Total written"), sm.written, format::bytes);
    s.opt(tr("Total read"), sm.read, format::bytes);

    let mut count = |label: String, n: Option<u64>| {
        if let Some(n) = n {
            s.level(label, n.to_string(), if n > 0 { Level::Caution } else { Level::Good });
        }
    };
    count(tr("Reallocated sectors"), sm.reallocated);
    count(tr("Pending sectors"), sm.pending);
    count(tr("Uncorrectable sectors"), sm.uncorrectable);
    count(tr("Media errors"), sm.media_errors);
    if let Some((have, min)) = sm.spare {
        s.level(tr("Spare blocks"), format!("{have}%"), if have < min { Level::Bad } else { Level::Good });
    }
    s.opt(tr("Unsafe shutdowns"), sm.unsafe_shutdowns, |n| n.to_string());
    if let Some(m) = sm.overheated_min.filter(|m| *m > 0) {
        s.level(tr("Time overheated"), trf("{} minutes", &[&m]), Level::Caution);
    }
    s
}

fn link_row(s: &mut Section, link: Option<hardware::Link>) {
    s.opt(tr("Connection"), link, |l| if l.now == l.max { l.now } else { trf("{} (up to {})", &[&l.now, &l.max]) });
}

// ---------- graphics ----------

fn gpu_sections() -> Vec<Section> {
    let mut out: Vec<Section> = hardware::gpus().iter().map(gpu_section).collect();
    if out.is_empty() {
        let mut s = Section::new(tr("Graphics Card"));
        s.note = tr("No graphics card was found.");
        out.push(s);
    }
    out
}

fn gpu_section(c: &hardware::GpuCard) -> Section {
    let mut s = Section::new(c.name.clone());
    s.subtitle = c.vendor.clone();
    let mut driver = c.driver.clone();

    const FIELDS: [&str; 11] = [
        "name", "driver_version", "vbios_version", "clocks.gr", "clocks.max.gr", "clocks.mem", "memory.used", "memory.total",
        "power.draw", "temperature.gpu", "utilization.gpu",
    ];
    if c.asleep {
        s.note = tr("Sleeping to save power. More details are shown while it is in use.");
    } else if c.driver == "nvidia" {
        if let Some(v) = gpu::nvidia_query(&FIELDS, &c.pci) {
            let f = |i: usize| v[i].clone().unwrap_or_default();
            let unit = |i: usize, u: &str| v[i].as_ref().map(|x| format!("{x} {u}")).unwrap_or_default();
            if !f(0).is_empty() {
                let chip = std::mem::replace(&mut s.title, f(0));
                s.row(tr("Chip"), chip);
            }
            driver = format!("nvidia {}", f(1));
            s.row(tr("Usage"), v[10].as_ref().map(|u| format!("{u}%")).unwrap_or_default());
            temp_row(&mut s, v[9].as_ref().and_then(|t| t.parse().ok()), temps::GPU_ZONES);
            let mib = |i: usize| v[i].as_ref().and_then(|m| m.parse::<u64>().ok()).map(|m| format::bytes(m << 20));
            if let (Some(used), Some(total)) = (mib(6), mib(7)) {
                s.row(tr("Video memory"), format!("{used} / {total}"));
            }
            s.row(tr("Current clock"), unit(3, "MHz"));
            s.row(tr("Highest clock"), unit(4, "MHz"));
            s.row(tr("Memory clock"), unit(5, "MHz"));
            s.row(tr("Power draw"), unit(8, "W"));
            s.row(tr("Video BIOS"), f(2));
        }
    } else {
        let pct = read_percent(&c.device);
        s.opt(tr("Usage"), pct, |p| format!("{p}%"));
        temp_row(&mut s, gpu::card_temp(&c.device), temps::GPU_ZONES);
        s.opt(tr("Video memory"), c.vram, |(u, t)| format!("{} / {}", format::bytes(u), format::bytes(t)));
        if let Some((now, max)) = c.clock {
            s.row(tr("Current clock"), format!("{now} MHz"));
            s.row(tr("Highest clock"), format!("{max} MHz"));
        }
        s.row(tr("Video BIOS"), crate::core::fsutil::read_string(c.device.join("vbios_version")).trim());
    }
    s.row(tr("Driver"), driver.trim());
    // Integrated graphics sit on the internal bus and report no usable link.
    link_row(&mut s, c.link.clone());
    s.row(tr("PCI address"), c.pci.clone());
    s.row(tr("Monitors"), c.monitors.join(", "));
    s
}

fn read_percent(device: &Path) -> Option<u32> {
    crate::core::fsutil::read_string(device.join("gpu_busy_percent")).trim().parse().ok()
}
