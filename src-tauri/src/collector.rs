//! Samples are read straight from /proc. Nothing is installed on the server and nothing keeps running there.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::*;

/// The counters behind every reading. Run on its own this is a single process on the server: no script to
/// send, no shell to start, and about a kilobyte to carry back.
pub const BASE: &str = "grep -v -e '^intr' -e '^softirq' /proc/uptime /proc/loadavg /proc/stat /proc/meminfo /proc/net/dev /proc/diskstats";

/// Everything dearer than the counters, each part only when `$1` asks for it:
/// s = facts about the host, d = filesystems, p = processes, g = graphics cards.
/// df and nvidia-smi can hang for good on a dead mount or a fallen card, so they run under `timeout`.
pub const SCRIPT: &str = r#"export LC_ALL=C
grep -v -e '^intr' -e '^softirq' /proc/uptime /proc/loadavg /proc/stat /proc/meminfo /proc/net/dev /proc/diskstats 2>/dev/null
guard=
case $1 in *[dg]*) timeout 10 true >/dev/null 2>&1 && guard='timeout 10' ;; esac
case $1 in *s*)
echo @@HOST
{ read -r name < /proc/sys/kernel/hostname; } 2>/dev/null || name=$(hostname 2>/dev/null); echo "$name"
{ read -r kernel < /proc/sys/kernel/osrelease; } 2>/dev/null || kernel=$(uname -r 2>/dev/null); echo "$kernel"
echo @@OS; ( . /etc/os-release 2>/dev/null && echo "$PRETTY_NAME" ) || uname -s
echo @@DOCKER; command -v docker >/dev/null 2>&1 && echo yes
;; esac
case $1 in *d*)
echo @@DF; $guard df -PkT 2>/dev/null
case $? in 0|124|137) ;; *) $guard df -Pk 2>/dev/null ;; esac
;; esac
case $1 in *p*)
echo @@PROCESSES
getconf CLK_TCK 2>/dev/null || echo 100
{ read -r up idle < /proc/uptime; } 2>/dev/null && echo "$up" || echo unknown
ps -e -o pid=,uid=,rss=,user:128=,comm= 2>/dev/null | awk -v probe="$$" '
  $1 ~ /^[0-9]+$/ && $1 != probe {
    path="/proc/" $1 "/stat"
    ok=(getline line < path); close(path)
    if (ok != 1 || !sub(/^.*\) /,"",line)) next
    if (split(line,f," ") < 22) next
    # After the last ") ", fields 12/13 are CPU ticks and field 20 is process start time.
    comm=$0; for (i=1; i<=4; i++) sub(/^[[:space:]]*[^[:space:]]+[[:space:]]*/, "", comm)
    printf "%s\t%s\t%s\t%.0f\t%s\t%s\t%s\n", $1, $2, f[20], f[12]+f[13], $3, $4, comm
  }'
;; esac
# The kernel keeps this count itself; walking /proc/net/tcp costs more the busier the server is.
echo @@TCP; awk '$1 == "Tcp:" { if (col) { print $col; exit } for (i = 2; i <= NF; i++) if ($i == "CurrEstab") col = i }' /proc/net/snmp 2>/dev/null
case $1 in *g*)
echo @@GPU; command -v nvidia-smi >/dev/null 2>&1 && $guard nvidia-smi --query-gpu=index,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,fan.speed,clocks.sm,utilization.memory --format=csv,noheader,nounits 2>/dev/null
echo @@AMD
for d in /sys/class/drm/card*/device; do
  [ -r "$d/gpu_busy_percent" ] || continue
  card=${d%/device}; used=0; total=0
  { read -r busy < "$d/gpu_busy_percent"; } 2>/dev/null || continue
  { read -r used < "$d/mem_info_vram_used"; } 2>/dev/null
  { read -r total < "$d/mem_info_vram_total"; } 2>/dev/null
  echo "${card##*/} $busy ${used:-0} ${total:-0}"
done
;; esac
echo @@END
"#;

/// The parts of a sample that cost more than reading counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Want {
    pub host: bool,
    pub disks: bool,
    pub procs: bool,
    pub gpus: bool,
}

impl Want {
    pub const ALL: Want = Want { host: true, disks: true, procs: true, gpus: true };

    pub fn any(self) -> bool {
        self.host || self.disks || self.procs || self.gpus
    }

    /// What to run on the server, and the script to feed it when the counters alone won't do.
    pub fn command(self) -> (String, Option<&'static [u8]>) {
        if !self.any() {
            return (BASE.into(), None);
        }
        let mut cmd = String::from("sh -s -- ");
        for (on, flag) in [(self.host, 's'), (self.disks, 'd'), (self.procs, 'p'), (self.gpus, 'g')] {
            if on { cmd.push(flag); }
        }
        (cmd, Some(SCRIPT.as_bytes()))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Raw {
    pub time: f64,
    pub uptime: Option<f64>,
    pub cpu: HashMap<String, Vec<u64>>,
    pub net: HashMap<String, (u64, u64)>,
    pub io: HashMap<String, (u64, u64)>,
    /// Share the previous detailed sample across lightweight host polls.
    processes: Arc<HashMap<i64, ProcessCounter>>,
    processes_at: f64,
    processes_uptime: Option<f64>,
}

impl Raw {
    /// Without a recent baseline the next process sample reports "not ready" instead of an average over
    /// however long nobody was looking.
    pub fn forget_processes(&mut self) {
        self.processes = Arc::default();
    }
}

#[derive(Clone, Copy, Debug)]
struct ProcessCounter {
    uid: u32,
    start: u64,
    ticks: u64,
}

const PROCESS_LIMIT: usize = 80;

fn sample_processes(lines: &[&str], s: &mut Snapshot, prev: Option<&Raw>) -> (Arc<HashMap<i64, ProcessCounter>>, f64, Option<f64>) {
    let clk: f64 = lines.first().and_then(|x| x.trim().parse().ok()).filter(|v: &f64| *v > 0.0 && v.is_finite()).unwrap_or(100.0);
    let uptime: Option<f64> = lines.get(1).and_then(|x| x.split_whitespace().next()).and_then(|x| x.parse().ok());
    let at = uptime.unwrap_or(s.time);
    let base = prev.filter(|p| !p.processes.is_empty() && p.processes_uptime.is_some() == uptime.is_some() && at > p.processes_at);
    let dt = base.map_or(0.0, |p| at - p.processes_at);
    let cores = s.cores.max(1) as f64;
    let mut processes = HashMap::new();
    let mut users: HashMap<&str, UserUse> = HashMap::new();
    for line in lines.iter().skip(2) {
        let fields: Vec<&str> = line.splitn(7, '\t').collect();
        let [pid, uid, start, ticks, rss, name, command] = fields.as_slice() else { continue };
        let (Ok(pid), Ok(uid), Ok(start), Ok(ticks), Ok(rss)) = (
            pid.parse::<i64>(), uid.parse::<u32>(), start.parse::<u64>(), ticks.parse::<u64>(), rss.parse::<u64>(),
        ) else { continue };
        if processes.insert(pid, ProcessCounter { uid, start, ticks }).is_some() { continue; }
        let delta = base.map_or(0, |p| match p.processes.get(&pid) {
            Some(old) if old.start == start && old.uid == uid => ticks.saturating_sub(old.ticks),
            // A process born inside this window contributes its lifetime ticks so far.
            _ if p.processes_uptime.is_some_and(|before| start as f64 / clk >= before) => ticks,
            _ => 0,
        });
        let core_used = if dt > 0.0 { delta as f64 / clk / dt } else { 0.0 };
        let rss = rss as f64 * 1024.0;
        let user = users.entry(*name).or_insert_with(|| UserUse { user: name.to_string(), ..Default::default() });
        user.cores += core_used;
        user.rss += rss;
        user.procs += 1;
        s.procs.push(ProcRow {
            pid, user: name.to_string(), command: command.to_string(), cpu: core_used * 100.0,
            mem: if s.mem_total > 0.0 { rss / s.mem_total * 100.0 } else { 0.0 }, rss,
        });
    }
    s.process_cpu_ready = base.is_some() && !processes.is_empty();
    s.users = users.into_values().map(|mut u| { u.cpu = (u.cores / cores * 100.0).min(100.0); u }).collect();
    s.users.sort_by(|a, b| b.cores.total_cmp(&a.cores).then(b.rss.total_cmp(&a.rss)).then(a.user.cmp(&b.user)));

    // Retain the leaders for both UI sort modes, not just the CPU leaders.
    s.procs.sort_by(|a, b| b.rss.total_cmp(&a.rss).then(a.pid.cmp(&b.pid)));
    let memory_top: std::collections::HashSet<i64> = s.procs.iter().take(PROCESS_LIMIT).map(|p| p.pid).collect();
    s.procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.rss.total_cmp(&a.rss)).then(a.pid.cmp(&b.pid)));
    let mut rank = 0;
    s.procs.retain(|p| { rank += 1; rank <= PROCESS_LIMIT || memory_top.contains(&p.pid) });
    (Arc::new(processes), at, uptime)
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Lines by section: `@@NAME` headings from the script, and the file each counter line was read from
/// (grep names it when it is given more than one file).
fn sections(out: &str) -> HashMap<&str, Vec<&str>> {
    let mut d: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut section = None;
    for line in out.lines() {
        if let Some(name) = line.strip_prefix("@@") {
            let name = name.trim();
            d.entry(name).or_default();
            section = Some(name);
        } else if let Some(name) = section {
            d.entry(name).or_default().push(line);
        } else if let Some((file, rest)) = line.strip_prefix("/proc/").and_then(|l| l.split_once(':')) {
            d.entry(file).or_default().push(rest);
        }
    }
    d
}

fn ws(s: &str) -> Vec<&str> {
    s.split_whitespace().collect()
}

/// Whole disks only (sda, vdb, xvdc, nvme0n1, mmcblk0): adding their partitions would count every byte twice.
fn whole_disk(name: &str) -> bool {
    let letters = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase());
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(rest) = name.strip_prefix("nvme") {
        return rest.split_once('n').is_some_and(|(controller, namespace)| digits(controller) && digits(namespace));
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return digits(rest);
    }
    ["xvd", "sd", "vd", "hd"].iter().any(|prefix| name.strip_prefix(prefix).is_some_and(letters))
}

const SKIP_TYPES: &[&str] = &[
    "tmpfs", "devtmpfs", "squashfs", "overlay", "efivarfs", "proc", "sysfs", "cgroup", "cgroup2", "nsfs",
    "fuse.lxcfs", "ramfs", "autofs", "devpts", "mqueue", "tracefs", "debugfs", "securityfs", "pstore", "bpf",
    "configfs", "fusectl", "hugetlbfs", "binfmt_misc", "rpc_pipefs", "shm",
];
const SKIP_MOUNTS: &[&str] = &["/snap/", "/run", "/dev", "/sys", "/proc", "/var/lib/docker", "/var/lib/kubelet"];
const VIRTUAL_IF: &[&str] = &["docker", "br-", "virbr", "cni", "flannel", "cali", "tun", "wg", "vnet", "kube"];

/// Turn one sample into a snapshot. Only the parts that were asked for are filled in; the caller keeps the
/// rest from the snapshot before.
pub fn build(out: &str, want: Want, prev: Option<&Raw>) -> Option<(Snapshot, Raw)> {
    let d = sections(out);
    // meminfo is read after stat, so its presence means the CPU lines are whole; the script says when it is done.
    if !d.contains_key("stat") || !d.contains_key("meminfo") || (want.any() && !d.contains_key("END")) {
        return None;
    }
    let t = now();
    let get = |k: &str| d.get(k).map(Vec::as_slice).unwrap_or_default();
    let first = |k: &str| get(k).first().copied();
    let uptime: Option<f64> = first("uptime").and_then(|line| line.split_whitespace().next()).and_then(|v| v.parse().ok());
    let prev = prev.filter(|p| p.uptime.zip(uptime).map_or(true, |(before, current)| current >= before));
    let dt = prev.map(|p| p.uptime.zip(uptime).map_or(t - p.time, |(before, current)| current - before)).unwrap_or(0.0);
    let mut s = Snapshot { time: t, uptime: uptime.unwrap_or(0.0), ..Default::default() };

    let host = get("HOST");
    s.hostname = host.first().map(|x| x.trim().to_string()).unwrap_or_default();
    s.kernel = host.get(1).map(|x| x.trim().to_string()).unwrap_or_default();
    s.os = first("OS").map(|x| x.to_string()).unwrap_or_default();
    if let Some(l) = first("loadavg") {
        let f = ws(l);
        s.load = f.iter().take(3).map(|v| v.parse().unwrap_or(0.0)).collect();
        s.procs_running = f.get(3).map(|x| x.to_string()).unwrap_or_default();
    }

    // CPU
    let mut cpu: HashMap<String, Vec<u64>> = HashMap::new();
    for line in get("stat") {
        let mut f = line.split_whitespace();
        let Some(name) = f.next().filter(|name| name.starts_with("cpu")) else { continue };
        let ticks: Vec<u64> = f.map(|v| v.parse().unwrap_or(0)).collect();
        if ticks.len() >= 4 {
            cpu.insert(name.to_string(), ticks);
        }
    }
    let busy = |key: &str| -> Option<(f64, f64)> {
        let a = cpu.get(key)?;
        let b = prev?.cpu.get(key)?;
        if a.len() < 5 || b.len() < 5 { return None; }
        let ta: f64 = a.iter().take(8).map(|&x| x as f64).sum();
        let tb: f64 = b.iter().take(8).map(|&x| x as f64).sum();
        let total = ta - tb;
        if total <= 0.0 { return None; }
        let idle = (a[3] as f64 + a[4] as f64) - (b[3] as f64 + b[4] as f64);
        Some((((total - idle) / total * 100.0).clamp(0.0, 100.0), ((a[4] as f64 - b[4] as f64).max(0.0) / total * 100.0)))
    };
    if let Some((c, w)) = busy("cpu") { s.cpu = c; s.iowait = w; }
    let mut cores: Vec<&String> = cpu.keys().filter(|k| k.len() > 3).collect();
    cores.sort_by_key(|k| k[3..].parse::<i64>().unwrap_or(0));
    s.cores = cores.len().max(1) as i64;
    s.per_core = cores.iter().map(|k| busy(k).map(|x| x.0).unwrap_or(0.0)).collect();

    // Memory
    let mut m: HashMap<&str, f64> = HashMap::new();
    for line in get("meminfo") {
        let f = ws(line);
        if f.len() >= 2 {
            m.insert(f[0].trim_end_matches(':'), f[1].parse::<f64>().unwrap_or(0.0) * 1024.0);
        }
    }
    let g = |k: &str| *m.get(k).unwrap_or(&0.0);
    s.mem_total = g("MemTotal");
    let cached = g("Cached") + g("SReclaimable");
    s.mem_avail = m.get("MemAvailable").copied().unwrap_or(g("MemFree") + g("Buffers") + cached);
    s.mem_used = (s.mem_total - s.mem_avail).max(0.0);
    s.mem_cache = g("Buffers") + cached;
    s.swap_total = g("SwapTotal");
    s.swap_used = (s.swap_total - g("SwapFree")).max(0.0);

    // Network
    let mut net = HashMap::new();
    for line in get("net/dev") {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let name = name.trim().to_string();
        let f = ws(rest);
        if f.len() < 9 { continue; }
        let rx: u64 = f[0].parse().unwrap_or(0);
        let tx: u64 = f[8].parse().unwrap_or(0);
        net.insert(name.clone(), (rx, tx));
        if name == "lo" || name.starts_with("veth") { continue; }
        let mut i = NetIface { name: name.clone(), rx, tx, ..Default::default() };
        if dt > 0.0 {
            if let Some(&(prx, ptx)) = prev.and_then(|p| p.net.get(&name)) {
                i.rx_rate = if rx >= prx { (rx - prx) as f64 / dt } else { 0.0 };
                i.tx_rate = if tx >= ptx { (tx - ptx) as f64 / dt } else { 0.0 };
            }
        }
        s.nets.push(i);
    }
    s.nets.sort_by(|a, b| (b.rx + b.tx).cmp(&(a.rx + a.tx)));
    for n in &s.nets {
        if VIRTUAL_IF.iter().any(|p| n.name.starts_with(p)) { continue; }
        s.rx_rate += n.rx_rate;
        s.tx_rate += n.tx_rate;
    }

    // Filesystems
    let df = get("DF");
    let has_type = df.first().map(|l| l.contains("Type")).unwrap_or(false);
    let o = if has_type { 1 } else { 0 };
    for line in df.iter().skip(1) {
        let f = ws(line);
        if f.len() < 6 + o { continue; }
        let fs = f[0].to_string();
        let kind = if has_type { f[1].to_string() } else { String::new() };
        let size = f[1 + o].parse::<f64>().unwrap_or(0.0) * 1024.0;
        let used = f[2 + o].parse::<f64>().unwrap_or(0.0) * 1024.0;
        let avail = f[3 + o].parse::<f64>().unwrap_or(0.0) * 1024.0;
        let mount = f[5 + o..].join(" ");
        if SKIP_TYPES.contains(&kind.as_str()) || size <= 0.0 || fs == "none" || fs == "tmpfs" { continue; }
        if SKIP_MOUNTS.iter().any(|p| mount.starts_with(p)) { continue; }
        if fs.starts_with("/dev/") && s.mounts.iter().any(|m| m.fs == fs) { continue; }
        s.mounts.push(Mount { fs, kind, mount, size, used, avail });
    }

    // Disk I/O
    let mut io = HashMap::new();
    for line in get("diskstats") {
        let f = ws(line);
        if f.len() < 10 || !whole_disk(f[2]) { continue; }
        let r = f[5].parse::<u64>().unwrap_or(0).wrapping_mul(512);
        let w = f[9].parse::<u64>().unwrap_or(0).wrapping_mul(512);
        io.insert(f[2].to_string(), (r, w));
        if dt > 0.0 {
            if let Some(&(pr, pw)) = prev.and_then(|p| p.io.get(f[2])) {
                if r >= pr { s.io_read += (r - pr) as f64 / dt; }
                if w >= pw { s.io_write += (w - pw) as f64 / dt; }
            }
        }
    }

    let (processes, processes_at, processes_uptime) = if want.procs {
        sample_processes(get("PROCESSES"), &mut s, prev)
    } else {
        prev.map(|p| (p.processes.clone(), p.processes_at, p.processes_uptime)).unwrap_or_default()
    };
    s.tcp = first("TCP").and_then(|x| x.trim().parse().ok()).unwrap_or(0);

    // GPUs
    for line in get("GPU") {
        let f: Vec<&str> = line.split(',').map(|x| x.trim()).collect();
        if f.len() < 5 { continue; }
        let Ok(index) = f[0].parse() else { continue };
        s.gpus.push(Gpu {
            index,
            name: f[1].to_string(),
            util: f[2].parse().unwrap_or(0.0),
            mem_used: f[3].parse::<f64>().unwrap_or(0.0) * 1_048_576.0,
            mem_total: f[4].parse::<f64>().unwrap_or(0.0) * 1_048_576.0,
            temp: f.get(5).and_then(|v| v.parse().ok()),
            power: f.get(6).and_then(|v| v.parse().ok()),
            power_limit: f.get(7).and_then(|v| v.parse().ok()),
            fan: f.get(8).and_then(|v| v.parse().ok()),
            clock_sm: f.get(9).and_then(|v| v.parse().ok()),
            mem_util: f.get(10).and_then(|v| v.parse().ok()),
        });
    }
    if s.gpus.is_empty() {
        for (i, line) in get("AMD").iter().enumerate() {
            let f = ws(line);
            if f.len() < 4 { continue; }
            s.gpus.push(Gpu {
                index: i as i64,
                name: format!("AMD {}", f[0]),
                util: f[1].parse().unwrap_or(0.0),
                mem_used: f[2].parse().unwrap_or(0.0),
                mem_total: f[3].parse().unwrap_or(0.0),
                ..Default::default()
            });
        }
    }
    s.has_docker = get("DOCKER").iter().any(|l| l.trim() == "yes");

    Some((s, Raw { time: t, uptime, cpu, net, io, processes, processes_at, processes_uptime }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A four-core machine as the server prints it: counter lines named by file, then whatever the script adds.
    fn counters(uptime: u64, busy: u64) -> String {
        let mut out = format!("/proc/uptime:{uptime}.00 0.00\n/proc/loadavg:0.50 0.25 0.10 2/345 6789\n");
        out.push_str(&format!("/proc/stat:cpu  {} 0 0 {} 0 0 0 0 0 0\n", busy * 4, (uptime * 100 - busy) * 4));
        for core in 0..4 {
            out.push_str(&format!("/proc/stat:cpu{core} {busy} 0 0 {} 0 0 0 0 0 0\n", uptime * 100 - busy));
        }
        out.push_str("/proc/stat:ctxt 123456\n/proc/meminfo:MemTotal:         102400 kB\n/proc/meminfo:MemAvailable:      25600 kB\n");
        out
    }

    fn poll(uptime: u64, procs: Option<&str>, prev: Option<&Raw>) -> (Snapshot, Raw) {
        let mut out = counters(uptime, 0);
        if let Some(procs) = procs {
            out.push_str(&format!("@@PROCESSES\n100\n{uptime}.0\n{procs}\n@@TCP\n7\n@@END\n"));
        }
        build(&out, Want { procs: procs.is_some(), ..Default::default() }, prev).unwrap()
    }

    #[test]
    fn process_exit_and_pid_reuse_do_not_hide_other_cpu_use() {
        let (first, before) = poll(100, Some(concat!(
            "11\t1000\t3200\t900\t512\talice\tlong (worker)\n",
            "12\t1000\t4500\t4500\t1024\talice\tsoon-exited\n",
            "13\t1001\t1300\t600\t768\tbob\told-pid",
        )), None);
        assert!(!first.process_cpu_ready);
        let (_, quick) = poll(101, None, Some(&before));
        assert!(Arc::ptr_eq(&before.processes, &quick.processes));
        let (after, _) = poll(103, Some(concat!(
            "11\t1000\t3200\t1050\t2048\talice\tlong (worker)\n",
            "13\t1001\t10100\t75\t768\tbob\tnew-pid\n",
            "14\t1000\t9000\t550\t1024\talice\tpreviously-unseen",
        )), Some(&quick));
        assert!(after.process_cpu_ready);
        let alice = after.users.iter().find(|u| u.user == "alice").unwrap();
        assert_eq!((alice.cores, alice.cpu, alice.rss, alice.procs), (0.5, 12.5, 3_145_728.0, 2));
        assert_eq!(after.procs.iter().find(|p| p.pid == 11).unwrap().command, "long (worker)");
        assert_eq!(after.procs.iter().find(|p| p.pid == 13).unwrap().cpu, 25.0);
        assert_eq!(after.procs.iter().find(|p| p.pid == 14).unwrap().cpu, 0.0);
        assert!(!poll(1, Some("11\t1000\t10\t5\t512\talice\tnew-boot"), Some(&quick)).0.process_cpu_ready);
    }

    #[test]
    fn keeps_memory_leaders_outside_the_top_cpu_pids() {
        let processes = (1..=100).map(|pid| format!("{pid}\t1000\t1000\t0\t{pid}\talice\tworker")).collect::<Vec<_>>().join("\n");
        let (_, before) = poll(100, Some(&processes), None);
        let processes = (1..=100).map(|pid| format!("{pid}\t1000\t1000\t{}\t{pid}\talice\tworker", 100 - pid)).collect::<Vec<_>>().join("\n");
        let (after, _) = poll(102, Some(&processes), Some(&before));
        assert_eq!(after.procs.first().unwrap().pid, 1);
        assert!(after.procs.iter().any(|p| p.pid == 100));
        assert_eq!(after.users[0].procs, 100);
    }

    #[test]
    fn a_stale_process_baseline_is_not_averaged_over() {
        let (_, mut before) = poll(100, Some("11\t1000\t3200\t900\t512\talice\tworker"), None);
        before.forget_processes();
        let (after, _) = poll(4000, Some("11\t1000\t3200\t9000\t512\talice\tworker"), Some(&before));
        assert!(!after.process_cpu_ready);
        assert_eq!(after.procs[0].cpu, 0.0);
    }

    #[test]
    fn bare_counters_give_rates_between_two_samples() {
        let lines = |rx: u64, sectors: u64| format!(concat!(
            "/proc/net/dev:Inter-|   Receive                                                |  Transmit\n",
            "/proc/net/dev: face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n",
            "/proc/net/dev:    lo: 999 9 0 0 0 0 0 0 999 9 0 0 0 0 0 0\n",
            "/proc/net/dev:  eth0: {} 10 0 0 0 0 0 0 {} 10 0 0 0 0 0 0\n",
            "/proc/net/dev:docker0: {} 10 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
            "/proc/diskstats:   8       0 sda 100 0 {} 0 50 0 {} 0 0 0 0\n",
            "/proc/diskstats:   8       1 sda1 100 0 {} 0 50 0 {} 0 0 0 0\n",
            "/proc/diskstats: 259       0 nvme0n1 100 0 {} 0 50 0 0 0 0 0 0\n",
        ), rx, rx / 2, rx, sectors, sectors * 2, sectors, sectors * 2, sectors);
        let (first, before) = build(&(counters(1000, 100) + &lines(1_000_000, 2000)), Want::default(), None).unwrap();
        assert_eq!((first.cores, first.cpu, first.per_core.len()), (4, 0.0, 4));
        assert_eq!((first.mem_total, first.mem_used), (104_857_600.0, 78_643_200.0));
        assert_eq!((first.load.as_slice(), first.procs_running.as_str()), ([0.5, 0.25, 0.1].as_slice(), "2/345"));
        let (second, _) = build(&(counters(1002, 150) + &lines(1_300_000, 2400)), Want::default(), Some(&before)).unwrap();
        assert_eq!(second.cpu, 25.0);
        assert_eq!(second.per_core, [25.0; 4]);
        // docker0 is listed but stays out of the machine's total; sda1 is part of sda.
        assert_eq!((second.rx_rate, second.tx_rate, second.nets.len()), (150_000.0, 75_000.0, 2));
        assert_eq!((second.io_read, second.io_write), (2.0 * 400.0 * 512.0 / 2.0, 800.0 * 512.0 / 2.0));
    }

    #[test]
    fn cut_off_samples_are_refused() {
        let whole = counters(100, 10);
        assert!(build(&whole, Want::default(), None).is_some());
        assert!(build(whole.split("/proc/meminfo").next().unwrap(), Want::default(), None).is_none());
        let want = Want { disks: true, ..Default::default() };
        assert!(build(&format!("{whole}@@DF\nFilesystem Type 1024-blocks Used Available Capacity Mounted on\n"), want, None).is_none());
        let (snap, _) = build(&format!("{whole}@@DF\nFilesystem Type 1024-blocks Used Available Capacity Mounted on\n/dev/sda1 ext4 1000 400 600 40% /\ntmpfs tmpfs 100 0 100 0% /dev/shm\n@@TCP\n12\n@@END\n"), want, None).unwrap();
        assert_eq!((snap.mounts.len(), snap.mounts[0].used, snap.tcp), (1, 409_600.0, 12));
    }

    #[test]
    fn only_whole_disks_are_counted() {
        for disk in ["sda", "sdaa", "vdb", "xvdc", "hda", "nvme0n1", "nvme10n2", "mmcblk0"] {
            assert!(whole_disk(disk), "{disk}");
        }
        for other in ["sda1", "sd", "nvme0n1p1", "nvme0", "nvmen1", "mmcblk0p1", "mmcblk", "loop0", "dm-0", "md0", "sr0", "vd1"] {
            assert!(!whole_disk(other), "{other}");
        }
    }

    #[test]
    fn the_command_names_only_the_parts_wanted() {
        assert_eq!(Want::default().command(), (BASE.to_string(), None));
        let (cmd, script) = Want { disks: true, gpus: true, ..Default::default() }.command();
        assert_eq!((cmd.as_str(), script), ("sh -s -- dg", Some(SCRIPT.as_bytes())));
        assert_eq!(Want::ALL.command().0, "sh -s -- sdpg");
    }

    /// Run the real script against a pretend /proc and /sys, with stand-ins for the tools a Mac doesn't have,
    /// and read what comes back the way the app would.
    #[cfg(unix)]
    fn run_script(shell: &str, flags: &str) -> String {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let root = std::env::temp_dir().join(format!("rackbook-script-{}-{}", std::process::id(), shell.replace('/', "_")));
        let _ = std::fs::remove_dir_all(&root);
        let file = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        };
        file("proc/uptime", "5000.25 9000.00\n");
        file("proc/loadavg", "1.50 1.00 0.50 3/400 4242\n");
        file("proc/stat", "cpu  400 0 400 3200 0 0 0 0 0 0\ncpu0 200 0 200 1600 0 0 0 0 0 0\ncpu1 200 0 200 1600 0 0 0 0 0 0\nintr 99999 1 2 3\nctxt 5\nsoftirq 1 2 3\n");
        file("proc/meminfo", "MemTotal:       8000000 kB\nMemFree:        1000000 kB\nMemAvailable:   6000000 kB\nSwapTotal:            0 kB\n");
        file("proc/net/dev", "Inter-|   Receive  |  Transmit\n face |bytes packets|bytes packets\n  eth0: 5000 5 0 0 0 0 0 0 7000 7 0 0 0 0 0 0\n");
        file("proc/diskstats", "   8       0 sda 10 0 800 0 20 0 1600 0 0 0 0\n");
        file("proc/net/snmp", "Ip: Forwarding DefaultTTL\nIp: 1 64\nTcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs\nTcp: 1 200 120000 -1 10 20 1 2 37 9999\n");
        file("proc/sys/kernel/hostname", "web-01\n");
        file("proc/sys/kernel/osrelease", "6.8.0-test\n");
        file("proc/4242/stat", "4242 (my (odd) name) S 1 4242 4242 0 -1 4194560 100 0 0 0 150 50 0 0 20 0 1 0 77777 1000000 250 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n");
        file("sys/class/drm/card0/device/gpu_busy_percent", "42\n");
        file("sys/class/drm/card0/device/mem_info_vram_used", "1048576\n");
        file("sys/class/drm/card0/device/mem_info_vram_total", "8388608\n");
        let tool = |name: &str, body: &str| {
            let path = file(&format!("bin/{name}"), &format!("#!/bin/sh\n{body}\n"));
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        tool("timeout", "shift; exec \"$@\"");
        tool("getconf", "echo 100");
        tool("ps", "printf '%s\\n' ' 4242  1000  2048 alice    my (odd) name' '    1     0   512 root     init'");
        tool("df", "case $1 in -PkT) ;; *) exit 9 ;; esac\nprintf '%s\\n' 'Filesystem Type 1024-blocks Used Available Capacity Mounted on' '/dev/sda1 ext4 1000000 250000 750000 25% /' 'tmpfs tmpfs 100 0 100 0% /run'");
        tool("docker", "exit 0");

        let script = SCRIPT.replace("/proc/", &format!("{}/proc/", root.display())).replace("/sys/class/", &format!("{}/sys/class/", root.display()));
        let mut child = Command::new(shell).args(["-s", "--", flags])
            .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().unwrap();
        child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        String::from_utf8(out.stdout).unwrap().replace(&format!("{}/proc/", root.display()), "/proc/")
    }

    #[cfg(unix)]
    #[test]
    fn the_script_runs_under_plain_posix_shells() {
        for shell in ["/bin/sh", "/bin/dash", "/bin/bash"] {
            if !std::path::Path::new(shell).exists() { continue; }
            let out = run_script(shell, "sdpg");
            let (s, _) = build(&out, Want::ALL, None).unwrap_or_else(|| panic!("{shell} gave an unreadable sample:\n{out}"));
            assert_eq!((s.hostname.as_str(), s.kernel.as_str(), s.has_docker), ("web-01", "6.8.0-test", true), "{shell}");
            assert_eq!((s.cores, s.uptime, s.mem_total, s.tcp), (2, 5000.25, 8_192_000_000.0, 37), "{shell}");
            assert_eq!((s.mounts.len(), s.mounts[0].mount.as_str()), (1, "/"), "{shell}");
            assert_eq!(s.nets[0].name, "eth0", "{shell}");
            // only the process whose /proc entry could be read is listed, with its name kept whole
            assert_eq!(s.procs.len(), 1, "{shell}");
            assert_eq!((s.procs[0].pid, s.procs[0].user.as_str(), s.procs[0].command.as_str(), s.procs[0].rss), (4242, "alice", "my (odd) name", 2_097_152.0), "{shell}");
            assert_eq!((s.gpus.len(), s.gpus[0].name.as_str(), s.gpus[0].util, s.gpus[0].mem_total), (1, "AMD card0", 42.0, 8_388_608.0), "{shell}");
            // the interrupt table is the one long line nobody reads
            assert!(!out.contains("intr") && !out.contains("softirq"), "{shell}");

            // asked for nothing but disks, the script leaves the rest alone
            let out = run_script(shell, "d");
            assert!(out.contains("@@DF") && !out.contains("@@HOST") && !out.contains("@@PROCESSES") && !out.contains("@@GPU"), "{shell}");
            let (s, _) = build(&out, Want { disks: true, ..Default::default() }, None).unwrap();
            assert_eq!((s.mounts.len(), s.procs.len(), s.gpus.len(), s.tcp), (1, 0, 0, 37), "{shell}");
        }
    }
}
