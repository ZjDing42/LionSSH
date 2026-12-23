//! Read-only Linux task manager sampling and validated process stop flow.
//!
//! All remote commands are fixed constants generated here. Renderer input can
//! never supply shell fragments. Disk I/O (`/proc/<pid>/io`) and per-process
//! TCP socket counters (`ss -H -tpin`) are read exclusively for processes owned
//! by the current SSH user; other users' entries remain `null`. No `sudo` is
//! used and no GPU data is queried.

use crate::gpu_process::{self, StopTicket};
use crate::ssh::Executor;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT: usize = 8 * 1024 * 1024;
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(12);
const STATIC_TIMEOUT: Duration = Duration::from_secs(12);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const HISTORY_LIMIT: usize = 60;
const TOKEN_LIFETIME_MS: u64 = 60_000;
const SNAPSHOT_MAX_AGE_MS: u64 = 30_000;
const MAX_STOP_TOKENS: usize = 64;
const DEFAULT_LINK_SPEED_MBPS: f64 = 1000.0;

const STATIC_PROBE_COMMAND: &str = r#"# Lion task manager static probe v1
LC_ALL=C
export LC_ALL
printf 'LION_TASK_STATIC_V1\n'
printf '===HEADER===\n'
uid=$(id -u 2>/dev/null || printf '')
user=$(id -un 2>/dev/null || printf '')
clk=$(getconf CLK_TCK 2>/dev/null || printf '100')
page=$(getconf PAGESIZE 2>/dev/null || printf '4096')
py3=0
command -v python3 >/dev/null 2>&1 && py3=1
ss=0
command -v ss >/dev/null 2>&1 && ss=1
hidepid=0
if awk '$2 == "/proc" { print $4 }' /proc/mounts 2>/dev/null | grep -Eq 'hidepid=(1|2|invisible|noaccess)'; then
  hidepid=1
fi
logical=$(grep -c '^cpu[0-9]' /proc/stat 2>/dev/null || printf '0')
printf 'uid\t%s\nuser\t%s\nclk\t%s\npage\t%s\npy3\t%s\nss\t%s\nhidepid\t%s\nlogical\t%s\n' "$uid" "$user" "$clk" "$page" "$py3" "$ss" "$hidepid" "$logical"
printf '===LSCPU===\n'
if command -v lscpu >/dev/null 2>&1; then
  lscpu 2>/dev/null || true
fi
printf '===CPUINFO===\n'
grep -m 1 -E '^model name[[:space:]]*:' /proc/cpuinfo 2>/dev/null || true
grep -m 1 -E '^flags[[:space:]]*:' /proc/cpuinfo 2>/dev/null || true
printf '===CPU_FREQ===\n'
printf 'base\t%s\n' "$(cat /sys/devices/system/cpu/cpu0/cpufreq/base_frequency 2>/dev/null || printf '')"
printf 'max\t%s\n' "$(cat /sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq 2>/dev/null || printf '')"
printf '===DISKS===\n'
if command -v lsblk >/dev/null 2>&1; then
  lsblk -b -d -P -o NAME,TYPE,SIZE,ROTA,TRAN,MODEL 2>/dev/null || true
else
  for d in /sys/block/*; do
    [ -d "$d" ] || continue
    bn=$(basename "$d")
    sz=$(cat "$d/size" 2>/dev/null || printf '0')
    bytes=$(( ${sz:-0} * 512 ))
    rota=$(cat "$d/queue/rotational" 2>/dev/null || printf '0')
    printf 'NAME="%s" TYPE="disk" SIZE="%s" ROTA="%s" TRAN="" MODEL=""\n' "$bn" "$bytes" "$rota"
  done
fi
printf '===MOUNTS===\n'
if command -v lsblk >/dev/null 2>&1; then
  lsblk -rno NAME,PKNAME,MOUNTPOINT 2>/dev/null || true
fi
printf '===NET===\n'
for n in /sys/class/net/*; do
  [ -e "$n" ] || continue
  bn=$(basename "$n")
  st=$(cat "$n/operstate" 2>/dev/null || printf 'unknown')
  sp=$(cat "$n/speed" 2>/dev/null || printf '')
  tp=$(cat "$n/type" 2>/dev/null || printf '')
  wl=0
  [ -d "$n/wireless" ] && wl=1
  printf 'IFACE\t%s\t%s\t%s\t%s\t%s\n' "$bn" "$st" "$sp" "$tp" "$wl"
done
if command -v ip >/dev/null 2>&1; then
  ip -o addr show 2>/dev/null | awk '{print "ADDR\t" $2 "\t" $3 "\t" $4}' || true
fi
printf '===PASSWD===\n'
if [ -r /etc/passwd ]; then
  awk -F: 'NF>=3 { printf "%s\t%s\n", $3, $1 }' /etc/passwd 2>/dev/null || true
fi
printf '===END===\n'"#;

const DYNAMIC_PYTHON_COMMAND: &str = r#"# Lion task manager sample py3 v1
LC_ALL=C
export LC_ALL
python3 - <<'LION_TM_PY'
import os, pwd, re, subprocess, time

my_uid = os.getuid()
has_ss = False
try:
    for d in os.environ.get('PATH', '').split(':'):
        p = os.path.join(d, 'ss')
        if os.path.isfile(p) and os.access(p, os.X_OK):
            has_ss = True
            break
except OSError:
    pass

def read_text(path, limit=0):
    try:
        with open(path, 'rb') as f:
            data = f.read(limit) if limit > 0 else f.read()
        return data.decode('utf-8', 'replace')
    except OSError:
        return ''

def clean_field(s, limit=160):
    if not s:
        return ''
    out = ''.join(' ' if ord(c) < 32 or ord(c) == 127 else c for c in s)
    return out.strip()[:limit]

def is_loopback(addr):
    # strip port after last ':'
    idx = addr.rfind(':')
    host = addr[:idx] if idx > 0 else addr
    host = host.strip('[]').split('%', 1)[0].lower()
    return host.startswith('127.') or host == '::1' or host.startswith('::ffff:127.')

out = ['LION_TASK_SAMPLE_V1']
out.append(f'===TIME===\n{int(time.monotonic() * 1000)}')

# CPU ticks
cpu_lines = []
for line in read_text('/proc/stat').splitlines():
    if line.startswith('cpu ') or (line.startswith('cpu') and len(line) > 3 and line[3].isdigit()):
        cpu_lines.append(line)
out.append('===CPU===\n' + '\n'.join(cpu_lines))

# SYS
uptime = read_text('/proc/uptime').split()
uptime_sec = uptime[0] if uptime else '0'
loadavg = read_text('/proc/loadavg').strip()
filenr = read_text('/proc/sys/fs/file-nr').strip()
freqs = []
try:
    for name in os.listdir('/sys/devices/system/cpu'):
        if name.startswith('cpu') and name[3:].isdigit():
            raw = read_text(f'/sys/devices/system/cpu/{name}/cpufreq/scaling_cur_freq').strip()
            if raw.isdigit():
                freqs.append(int(raw) / 1000.0)
except OSError:
    pass
if not freqs:
    for line in read_text('/proc/cpuinfo').splitlines():
        if line.startswith('cpu MHz'):
            parts = line.split(':', 1)
            if len(parts) == 2:
                try:
                    freqs.append(float(parts[1].strip()))
                except ValueError:
                    pass
avg_mhz = f'{sum(freqs) / len(freqs):.1f}' if freqs else ''
out.append(f'===SYS===\nuptime\t{uptime_sec}\nloadavg\t{loadavg}\nfilenr\t{filenr}\nfreq_mhz\t{avg_mhz}')

# MEM
mem_keys = {
    'MemTotal', 'MemFree', 'MemAvailable', 'Buffers', 'Cached',
    'SwapTotal', 'SwapFree', 'Committed_AS', 'CommitLimit',
    'SReclaimable', 'SUnreclaim', 'Shmem', 'Slab',
}
mem_lines = []
for line in read_text('/proc/meminfo').splitlines():
    if ':' not in line:
        continue
    k, v = line.split(':', 1)
    if k in mem_keys:
        num = v.strip().split()
        if num and num[0].isdigit():
            mem_lines.append(f'{k}\t{num[0]}')
out.append('===MEM===\n' + '\n'.join(mem_lines))

# DISKSTATS
disk_lines = []
for line in read_text('/proc/diskstats').splitlines():
    parts = line.split()
    if len(parts) >= 14:
        # name, reads, sectors_read, read_ms, writes, sectors_written, write_ms, in_progress, io_ms
        disk_lines.append(f'{parts[2]}\t{parts[3]}\t{parts[5]}\t{parts[6]}\t{parts[7]}\t{parts[9]}\t{parts[10]}\t{parts[11]}\t{parts[12]}')
out.append('===DISK===\n' + '\n'.join(disk_lines))

# NETDEV
net_lines = []
for line in read_text('/proc/net/dev').splitlines()[2:]:
    if ':' not in line:
        continue
    iface, rest = line.split(':', 1)
    parts = rest.split()
    if len(parts) >= 9:
        net_lines.append(f'{iface.strip()}\t{parts[0]}\t{parts[8]}')
out.append('===NET===\n' + '\n'.join(net_lines))

# MOUNT_USAGE (O(1) statvfs syscall per st_dev; emit all non-/snap/ mountpoints)
def unescape_mount(p):
    return re.sub(r'\\([0-7]{3})', lambda m: chr(int(m.group(1), 8)), p)

vfs_by_dev = {}
mount_usage_lines = []
for line in read_text('/proc/mounts').splitlines():
    parts = line.split()
    if len(parts) < 3:
        continue
    src, mp_raw, fstype = parts[0], parts[1], parts[2]
    if not src.startswith('/dev/'):
        continue
    if fstype in ('squashfs', 'devtmpfs', 'tmpfs', 'proc', 'sysfs', 'cgroup', 'cgroup2', 'overlay', 'autofs', 'fusectl', 'debugfs', 'tracefs', 'securityfs', 'pstore', 'bpf', 'configfs'):
        continue
    mp = unescape_mount(mp_raw)
    if mp.startswith('/snap/'):
        continue
    try:
        st = os.stat(mp)
        cached = vfs_by_dev.get(st.st_dev)
        if cached is None:
            vfs = os.statvfs(mp)
            block_size = vfs.f_frsize or vfs.f_bsize
            total = vfs.f_blocks * block_size
            if total <= 0:
                continue
            used = max(0, (vfs.f_blocks - vfs.f_bfree) * block_size)
            avail = max(0, vfs.f_bavail * block_size)
            cached = (total, used, avail)
            vfs_by_dev[st.st_dev] = cached
        total, used, avail = cached
        mp_clean = clean_field(mp, 160)
        mount_usage_lines.append(f'{mp_clean}\t{st.st_dev}\t{total}\t{used}\t{avail}')
    except OSError:
        continue
out.append('===MOUNT_USAGE===\n' + '\n'.join(mount_usage_lines))

# Build process list
uid_cache = {}
def resolve_user(u):
    if u in uid_cache:
        return uid_cache[u]
    try:
        name = pwd.getpwuid(u).pw_name
    except KeyError:
        name = str(u)
    name = clean_field(name, 64) or str(u)
    uid_cache[u] = name
    return name

my_pids = set()
ppid_map = {}
uid_map = {}
proc_lines = []
try:
    entries = list(os.scandir('/proc'))
except OSError:
    entries = []

for entry in entries:
    name = entry.name
    if not name.isdigit():
        continue
    try:
        st = entry.stat(follow_symlinks=False)
        uid = st.st_uid
        with open(f'/proc/{name}/stat', 'rb') as f:
            statline = f.read().decode('utf-8', 'replace')
    except OSError:
        continue
    lp = statline.find('(')
    rp = statline.rfind(')')
    if lp < 0 or rp <= lp:
        continue
    comm = clean_field(statline[lp + 1:rp], 64)
    fields = statline[rp + 2:].split()
    if len(fields) < 22:
        continue
    state = fields[0][:1]
    ppid = fields[1]
    utime = fields[11]
    stime = fields[12]
    threads = fields[17]
    start_ticks = fields[19]
    rss_pages = fields[21]
    pid_i = int(name)
    try:
        ppid_map[pid_i] = int(ppid)
    except ValueError:
        ppid_map[pid_i] = 0
    uid_map[pid_i] = uid

    cmd_raw = read_text(f'/proc/{name}/cmdline', 256)
    cmdline = clean_field(cmd_raw.replace('\x00', ' '), 180) if cmd_raw else ''

    # STRICT RULE: read /proc/<pid>/io ONLY for processes owned by the current SSH user.
    io_r = ''
    io_w = ''
    if uid == my_uid:
        my_pids.add(pid_i)
        io_text = read_text(f'/proc/{name}/io')
        if io_text:
            for il in io_text.splitlines():
                if il.startswith('read_bytes:'):
                    v = il.split(':', 1)[1].strip()
                    if v.isdigit():
                        io_r = v
                elif il.startswith('write_bytes:'):
                    v = il.split(':', 1)[1].strip()
                    if v.isdigit():
                        io_w = v

    uname = resolve_user(uid)
    proc_lines.append(f'{name}\t{ppid}\t{uid}\t{uname}\t{state}\t{threads}\t{utime}\t{stime}\t{start_ticks}\t{rss_pages}\t{io_r}\t{io_w}\t{comm}\t{cmdline}')

# Protected ancestor PIDs belonging to current user (prevents killing active SSH session)
protected = set()
cur = os.getpid()
seen = set()
while cur > 1 and cur not in seen:
    seen.add(cur)
    if uid_map.get(cur) == my_uid:
        protected.add(cur)
    nxt = ppid_map.get(cur, 0)
    if nxt <= 1 or nxt == cur:
        break
    cur = nxt

out.append('===PROTECTED===\n' + '\n'.join(str(p) for p in sorted(protected)))
out.append('===PROC===\n' + '\n'.join(proc_lines))

# STRICT RULE: parse ss -H -tpin ONLY for sockets owned by current SSH user PIDs.
ss_ok = False
sock_lines = []
if has_ss and my_pids:
    try:
        res = subprocess.run(['ss', '-H', '-tpin'], capture_output=True, text=True, timeout=2.0)
        if res.returncode == 0:
            ss_ok = True
            pid_re = re.compile(r'pid=(\d+)')
            sent_re = re.compile(r'\bbytes_sent:(\d+)')
            recv_re = re.compile(r'\bbytes_received:(\d+)')
            cur_pid = None
            cur_local = ''
            cur_peer = ''
            for line in res.stdout.splitlines():
                if not line:
                    continue
                if not line[0].isspace():
                    cur_pid = None
                    if 'users:(' not in line:
                        continue
                    cols = line.split()
                    offset = 1 if cols and cols[0] in ('tcp', 'udp', 'raw', 'sctp') else 0
                    if len(cols) < 5 + offset:
                        continue
                    local_addr = cols[3 + offset]
                    peer_addr = cols[4 + offset]
                    if is_loopback(local_addr) and is_loopback(peer_addr):
                        continue
                    m = pid_re.search(line)
                    if not m:
                        continue
                    spid = int(m.group(1))
                    if spid in my_pids:
                        cur_pid = spid
                        cur_local = local_addr
                        cur_peer = peer_addr
                elif cur_pid is not None:
                    ms = sent_re.search(line)
                    mr = recv_re.search(line)
                    bs = ms.group(1) if ms else '0'
                    br = mr.group(1) if mr else '0'
                    if ms or mr:
                        sock_lines.append(f'{cur_pid}\t{cur_local}\t{cur_peer}\t{bs}\t{br}')
                    cur_pid = None
    except Exception:
        ss_ok = False
elif has_ss and not my_pids:
    ss_ok = True

out.insert(2, '===MODE===\npython3\t' + ('1' if ss_ok else '0'))
out.append('===SOCK===\n' + '\n'.join(sock_lines))
out.append('===END===')
print('\n'.join(out))
LION_TM_PY"#;

const DYNAMIC_FALLBACK_COMMAND: &str = r#"# Lion task manager sample sh v1
LC_ALL=C
export LC_ALL
my_uid=$(id -u 2>/dev/null || printf '0')
printf 'LION_TASK_SAMPLE_V1\n'
printf '===TIME===\n'
awk '{printf "%.0f\n", $1 * 1000}' /proc/uptime 2>/dev/null || date +%s000
printf '===MODE===\nfallback\t0\n'
printf '===CPU===\n'
grep -E '^cpu([0-9]+)? ' /proc/stat 2>/dev/null || true
printf '===SYS===\n'
up=$(awk '{print $1}' /proc/uptime 2>/dev/null || printf '0')
la=$(cat /proc/loadavg 2>/dev/null || printf '')
fn=$(cat /proc/sys/fs/file-nr 2>/dev/null || printf '')
fm=$(awk -F: '/^cpu MHz/ {s+=$2; c++} END {if (c>0) printf "%.1f", s/c}' /proc/cpuinfo 2>/dev/null || printf '')
printf 'uptime\t%s\nloadavg\t%s\nfilenr\t%s\nfreq_mhz\t%s\n' "$up" "$la" "$fn" "$fm"
printf '===MEM===\n'
awk -F: '/^(MemTotal|MemFree|MemAvailable|Buffers|Cached|SwapTotal|SwapFree|Committed_AS|CommitLimit|SReclaimable|SUnreclaim|Shmem|Slab):/ {gsub(/[^0-9]/,"",$2); printf "%s\t%s\n",$1,$2}' /proc/meminfo 2>/dev/null || true
printf '===DISK===\n'
awk 'NF>=14 {printf "%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n",$3,$4,$6,$7,$8,$10,$11,$12,$13}' /proc/diskstats 2>/dev/null || true
printf '===NET===\n'
awk 'NR>2 && index($0,":")>0 {sub(/:/," ",$0); printf "%s\t%s\t%s\n",$1,$2,$10}' /proc/net/dev 2>/dev/null || true
printf '===MOUNT_USAGE===\n'
df -Plk 2>/dev/null | awk 'NR>1 && $1 ~ /^\/dev\// { mp=$6; for (i=7; i<=NF; i++) mp=mp" "$i; if (mp !~ /^\/snap\//) printf "%s\t%s\t%.0f\t%.0f\t%.0f\n", mp, $1, $2*1024, $3*1024, $4*1024 }' || true
printf '===PROTECTED===\n'
p=$$
seen=" "
while [ "$p" -gt 1 ] 2>/dev/null; do
  case "$seen" in *" $p "*) break;; esac
  seen="$seen$p "
  puid=""
  while IFS=': 	' read -r key val _rest; do
    if [ "$key" = "Uid" ]; then puid="$val"; break; fi
  done < "/proc/$p/status" 2>/dev/null || true
  [ "$puid" = "$my_uid" ] && printf '%s\n' "$p"
  statline=$(cat "/proc/$p/stat" 2>/dev/null) || break
  rest=${statline##*) }
  set -- $rest
  p=${2:-0}
done
printf '===PROC===\n'
ps_rows=$(ps -eo pid=,ppid=,uid=,user:64=,stat=,nlwp=,rss=,comm= 2>/dev/null) || ps_rows=""
printf '%s\n' "$ps_rows" | while read -r pid ppid uid uname st nlwp rss comm; do
  [ -n "$pid" ] || continue
  utime=0; stime=0; start=0; pages=0
  if IFS= read -r statline 2>/dev/null < "/proc/$pid/stat"; then
    rest=${statline##*) }
    set -- $rest
    if [ "$#" -ge 22 ]; then
      utime=${12}; stime=${13}; start=${20}; pages=${22}
    elif [ "$#" -ge 20 ]; then
      utime=${12}; stime=${13}; start=${20}
    fi
  fi
  io_r=""; io_w=""
  if [ "$uid" = "$my_uid" ] && [ -r "/proc/$pid/io" ]; then
    while IFS=': ' read -r k v; do
      case "$k" in
        read_bytes) io_r="$v";;
        write_bytes) io_w="$v";;
      esac
    done < "/proc/$pid/io" 2>/dev/null || true
  fi
  cmd=""
  if [ -r "/proc/$pid/cmdline" ]; then
    cmd=$(tr '\000\t\n\r' '    ' < "/proc/$pid/cmdline" 2>/dev/null | cut -c1-180 || printf '')
  fi
  st1=${st%"${st#?}"}
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$pid" "$ppid" "$uid" "$uname" "$st1" "$nlwp" "$utime" "$stime" "$start" "$pages" "$io_r" "$io_w" "$comm" "$cmd"
done
printf '===SOCK===\n'
printf '===END===\n'"#;

fn now_ms() -> u64 {
    crate::service::now()
}

fn push_history(buf: &mut VecDeque<f64>, value: f64) {
    if buf.len() >= HISTORY_LIMIT {
        buf.pop_front();
    }
    let clean = if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    };
    buf.push_back((clean * 100.0).round() / 100.0);
}

fn history_vec(buf: &VecDeque<f64>) -> Vec<f64> {
    buf.iter().copied().collect()
}

#[derive(Clone, Debug)]
struct DiskInfo {
    name: String,
    model: String,
    size_bytes: u64,
    media_type: String,
    mount_points: Vec<String>,
}

#[derive(Clone, Debug)]
struct NetInfo {
    name: String,
    state: String,
    speed_mbps: Option<f64>,
    is_wireless: bool,
    ipv4: Vec<String>,
    ipv6: Vec<String>,
}

#[derive(Clone, Debug)]
struct StaticHostInfo {
    uid: u32,
    username: String,
    page_size: u64,
    has_python3: bool,
    hide_pid: bool,
    cpu_model: String,
    architecture: String,
    sockets: Option<u32>,
    physical_cores: Option<u32>,
    logical_cores: u32,
    virtualization: String,
    base_speed_mhz: Option<f64>,
    max_speed_mhz: Option<f64>,
    l1_cache: String,
    l2_cache: String,
    l3_cache: String,
    disks: Vec<DiskInfo>,
    networks: Vec<NetInfo>,
    passwd_users: HashMap<u32, String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct CpuTicks {
    total: u64,
    idle: u64,
    kernel: u64,
}

impl CpuTicks {
    fn from_line(line: &str) -> Option<(String, Self)> {
        let mut parts = line.split_whitespace();
        let name = parts.next()?.to_owned();
        let nums: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
        if nums.len() < 4 {
            return None;
        }
        let user = nums[0];
        let nice = nums[1];
        let system = nums[2];
        let idle = nums[3];
        let iowait = nums.get(4).copied().unwrap_or(0);
        let irq = nums.get(5).copied().unwrap_or(0);
        let softirq = nums.get(6).copied().unwrap_or(0);
        let steal = nums.get(7).copied().unwrap_or(0);
        // guest/guest_nice are already included in user/nice on Linux /proc/stat
        let total = user
            .saturating_add(nice)
            .saturating_add(system)
            .saturating_add(idle)
            .saturating_add(iowait)
            .saturating_add(irq)
            .saturating_add(softirq)
            .saturating_add(steal);
        let idle_all = idle.saturating_add(iowait);
        let kernel = system.saturating_add(irq).saturating_add(softirq);
        Some((
            name,
            Self {
                total,
                idle: idle_all,
                kernel,
            },
        ))
    }
}

#[derive(Clone, Debug, Default)]
struct DiskRaw {
    reads: u64,
    sectors_read: u64,
    read_ms: u64,
    writes: u64,
    sectors_written: u64,
    write_ms: u64,
    in_progress: u64,
    io_ms: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct NetRaw {
    rx_bytes: u64,
    tx_bytes: u64,
}

#[derive(Clone, Debug)]
struct MountUsageRaw {
    path: String,
    dev_id: String,
    total_bytes: u64,
    used_bytes: u64,
    avail_bytes: u64,
}

#[derive(Clone, Debug)]
struct ProcRaw {
    pid: u32,
    ppid: u32,
    uid: u32,
    username: String,
    state: String,
    threads: u32,
    utime: u64,
    stime: u64,
    start_ticks: u64,
    rss_pages: u64,
    io_read_bytes: Option<u64>,
    io_write_bytes: Option<u64>,
    name: String,
    command: String,
}

#[derive(Clone, Debug)]
struct RawSample {
    mono_ms: u64,
    mode_python: bool,
    has_ss: bool,
    cpu_agg: CpuTicks,
    cpu_cores: Vec<(u32, CpuTicks)>,
    uptime_sec: f64,
    load_avg: [f64; 3],
    running_threads: u64,
    total_threads: u64,
    handles: u64,
    current_speed_mhz: Option<f64>,
    mem: HashMap<String, u64>,
    disks: HashMap<String, DiskRaw>,
    mount_usages: Vec<MountUsageRaw>,
    nets: HashMap<String, NetRaw>,
    protected_pids: HashSet<u32>,
    procs: Vec<ProcRaw>,
    // (pid, local, peer) -> total tcp bytes (sent + received)
    sockets: HashMap<(u32, String, String), u64>,
}

#[derive(Clone, Debug)]
struct CachedProc {
    uid: u32,
    username: String,
    name: String,
    command: String,
    start_ticks: u64,
    is_own: bool,
    protected: bool,
}

#[derive(Default)]
struct PrevCounters {
    mono_ms: u64,
    cpu_agg: CpuTicks,
    cpu_cores: HashMap<u32, CpuTicks>,
    disks: HashMap<String, DiskRaw>,
    nets: HashMap<String, NetRaw>,
    procs: HashMap<(u32, u64), (u64, Option<u64>)>, // (cpu_ticks, io_total_bytes)
    sockets: HashMap<(u32, String, String), u64>,
}

#[derive(Default)]
struct DiskHistory {
    active: VecDeque<f64>,
    read_bps: VecDeque<f64>,
    write_bps: VecDeque<f64>,
}

#[derive(Default)]
struct NetHistory {
    rx_bps: VecDeque<f64>,
    tx_bps: VecDeque<f64>,
}

#[derive(Default)]
struct PerfHistory {
    cpu_total: VecDeque<f64>,
    cpu_kernel: VecDeque<f64>,
    cores: HashMap<u32, VecDeque<f64>>,
    mem_percent: VecDeque<f64>,
    disks: HashMap<String, DiskHistory>,
    nets: HashMap<String, NetHistory>,
}

#[derive(Default)]
struct SamplerState {
    host: Option<StaticHostInfo>,
    prev: Option<PrevCounters>,
    history: PerfHistory,
    sample_count: u64,
    last_sample_at: u64,
    last_processes: HashMap<u32, CachedProc>,
}

pub struct TaskManager {
    executor: Arc<dyn Executor>,
    cancel: CancellationToken,
    sample_lock: AsyncMutex<()>,
    state: AsyncMutex<SamplerState>,
    stop_tokens: AsyncMutex<HashMap<String, StopTicket>>,
}

impl TaskManager {
    pub fn new(executor: Arc<dyn Executor>) -> Arc<Self> {
        Arc::new(Self {
            executor,
            cancel: CancellationToken::new(),
            sample_lock: AsyncMutex::new(()),
            state: AsyncMutex::new(SamplerState::default()),
            stop_tokens: AsyncMutex::new(HashMap::new()),
        })
    }

    pub fn stop(&self) {
        self.cancel.cancel();
        if let Ok(mut tokens) = self.stop_tokens.try_lock() {
            tokens.clear();
        }
    }

    fn ensure_active(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            Err("SSH 连接已断开".into())
        } else {
            Ok(())
        }
    }

    async fn exec_checked(&self, command: &str, timeout: Duration) -> Result<String, String> {
        self.ensure_active()?;
        let output = tokio::select! {
            _ = self.cancel.cancelled() => return Err("SSH 连接已断开".into()),
            result = self.executor.exec(command, timeout, MAX_OUTPUT) => result?,
        };
        self.ensure_active()?;
        if output.exit_code.unwrap_or(1) != 0 {
            let detail = output.stderr.trim();
            if detail.is_empty() {
                return Err(format!("查询失败（退出码 {}）", output.exit_code.unwrap_or(1)));
            }
            return Err(format!(
                "任务管理器查询失败：{}",
                detail.chars().take(240).collect::<String>()
            ));
        }
        Ok(output.stdout)
    }

    async fn exec_stop(&self, command: &str, timeout: Duration) -> Result<String, String> {
        self.ensure_active()?;
        let output = tokio::select! {
            _ = self.cancel.cancelled() => return Err("SSH 连接已断开".into()),
            result = self.executor.exec(command, timeout, MAX_OUTPUT) => result?,
        };
        self.ensure_active()?;
        if output.exit_code.unwrap_or(1) != 0 {
            let detail = output.stderr.trim();
            if detail.is_empty() {
                return Err(format!("查询失败（退出码 {}）", output.exit_code.unwrap_or(1)));
            }
            return Err(neutralize_process_error(detail.chars().take(240).collect()));
        }
        Ok(output.stdout)
    }

    pub async fn sample(&self) -> Result<Value, String> {
        let _guard = self.sample_lock.lock().await;
        self.ensure_active()?;

        let mut host = {
            let guard = self.state.lock().await;
            guard.host.clone()
        };
        if host.is_none() {
            let static_out = self
                .exec_checked(STATIC_PROBE_COMMAND, STATIC_TIMEOUT)
                .await?;
            let parsed = parse_static_probe(&static_out)?;
            let mut guard = self.state.lock().await;
            guard.host = Some(parsed.clone());
            host = Some(parsed);
        }
        let host = host.unwrap();

        let command = if host.has_python3 {
            DYNAMIC_PYTHON_COMMAND
        } else {
            DYNAMIC_FALLBACK_COMMAND
        };
        let raw_out = self.exec_checked(command, SAMPLE_TIMEOUT).await?;
        let raw = parse_dynamic_sample(&raw_out, &host)?;

        let mut guard = self.state.lock().await;
        let snapshot = build_snapshot(&mut guard, &host, raw, now_ms());
        Ok(snapshot)
    }

    pub async fn prepare_stop(&self, pid_value: &Value, expected_start: &str) -> Result<Value, String> {
        self.ensure_active()?;
        let pid = gpu_process::pid(pid_value).map_err(|_| "进程编号无效".to_string())?;
        let cached = {
            let guard = self.state.lock().await;
            if guard.last_sample_at == 0
                || now_ms().saturating_sub(guard.last_sample_at) > SNAPSHOT_MAX_AGE_MS
            {
                return Err("进程列表已过期，请先刷新".into());
            }
            let proc_info = guard
                .last_processes
                .get(&pid)
                .cloned()
                .ok_or("进程已经退出，请刷新列表")?;
            if proc_info.start_ticks == 0 || proc_info.start_ticks.to_string() != expected_start {
                return Err("进程已变化，请重新确认".into());
            }
            if !proc_info.is_own {
                return Err("无法关闭其他用户的进程".into());
            }
            if proc_info.protected {
                return Err("不能结束当前 SSH 连接进程".into());
            }
            proc_info
        };

        let query = gpu_process::query(&[pid]).map_err(neutralize_process_error)?;
        let out = self.exec_stop(&query, STOP_TIMEOUT).await?;
        let live_map = gpu_process::parse(&out, &[pid]).map_err(neutralize_process_error)?;
        let live = live_map.get(&pid).ok_or("进程已经退出，请刷新列表")?;
        if live["canStop"] != true {
            return Err("无法关闭其他用户的进程".into());
        }
        let live_uid = live["uid"]
            .as_u64()
            .ok_or("无法读取进程归属")? as u32;
        let live_started = live["startTicks"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .ok_or("进程已变化，请重新确认")?;
        if live_uid != cached.uid || live_started != cached.start_ticks {
            return Err("进程已变化，请重新确认".into());
        }

        self.ensure_active()?;
        let expires = now_ms() + TOKEN_LIFETIME_MS;
        let token = uuid::Uuid::new_v4().to_string();
        let mut tokens = self.stop_tokens.lock().await;
        tokens.retain(|_, ticket| ticket.expires > now_ms());
        if tokens.len() >= MAX_STOP_TOKENS {
            return Err("请关闭已有确认框后重试".into());
        }
        tokens.insert(
            token.clone(),
            StopTicket {
                pid,
                uid: live_uid,
                started: live_started,
                expires,
            },
        );
        Ok(json!({
            "pid": pid,
            "name": cached.name,
            "username": cached.username,
            "command": cached.command,
            "token": token,
            "expiresAt": expires,
        }))
    }

    pub async fn stop_process(&self, token: &str, mode: &str) -> Result<Value, String> {
        self.ensure_active()?;
        let ticket = self
            .stop_tokens
            .lock()
            .await
            .remove(token)
            .ok_or("结束进程确认已过期，请重新确认")?;
        if ticket.expires <= now_ms() {
            return Err("结束进程确认已过期，请重新确认".into());
        }
        let command = gpu_process::stop_command(&ticket, mode).map_err(neutralize_process_error)?;
        let out = self.exec_stop(&command, STOP_TIMEOUT).await?;
        if out.trim() != "LION_GPU_SIGNAL_SENT" {
            return Err("结束结果暂时无法确认，请刷新进程列表".into());
        }
        Ok(json!({ "pid": ticket.pid, "signalled": true }))
    }
}

fn neutralize_process_error(err: String) -> String {
    match err.trim() {
        "只能结束自己的 GPU 进程" => "无法关闭其他用户的进程".into(),
        "无法读取 GPU 进程归属" => "无法读取进程归属".into(),
        "GPU 进程信息不完整" => "进程信息不完整".into(),
        "GPU 进程编号无效" => "进程编号无效".into(),
        other => other.to_owned(),
    }
}

fn split_sections<'a>(input: &'a str, marker: &str) -> Result<HashMap<&'a str, Vec<&'a str>>, String> {
    let trimmed = input.trim_start_matches('\u{feff}');
    let mut lines = trimmed.lines();
    let first = lines.next().unwrap_or("").trim();
    if first != marker {
        return Err("任务管理器返回了无法识别的数据".into());
    }
    let mut sections: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    let mut current: Option<&'a str> = None;
    let mut ended = false;
    for line in lines {
        let t = line.trim_end_matches('\r');
        if let Some(name) = t.strip_prefix("===").and_then(|s| s.strip_suffix("===")) {
            if name == "END" {
                ended = true;
                break;
            }
            current = Some(name);
            sections.entry(name).or_default();
            continue;
        }
        if let Some(name) = current {
            sections.entry(name).or_default().push(t);
        }
    }
    if !ended {
        return Err("任务管理器返回的数据不完整".into());
    }
    Ok(sections)
}

fn parse_kv_pairs(lines: &[&str]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once('\t') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

fn parse_lsblk_pairs(line: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key = line[key_start..i].trim().to_owned();
        i += 1; // skip '='
        if i >= bytes.len() || bytes[i] != b'"' {
            break;
        }
        i += 1; // skip opening '"'
        let mut value = String::new();
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
            }
            if let Some(ch) = line[i..].chars().next() {
                value.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
        }
        if !key.is_empty() {
            map.insert(key, value);
        }
    }
    map
}

fn is_nvme_multipath_child(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("nvme") else {
        return false;
    };
    let mut chars = rest.chars().peekable();
    let mut saw_ctrl = false;
    while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
        saw_ctrl = true;
        chars.next();
    }
    if !saw_ctrl || chars.next() != Some('c') {
        return false;
    }
    let mut saw_sub = false;
    while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
        saw_sub = true;
        chars.next();
    }
    if !saw_sub || chars.next() != Some('n') {
        return false;
    }
    let mut saw_ns = false;
    while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
        saw_ns = true;
        chars.next();
    }
    saw_ns && chars.next().is_none()
}

fn is_physical_disk_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    for prefix in ["loop", "ram", "zram", "fd", "sr", "dm-", "md"] {
        if name.starts_with(prefix) {
            return false;
        }
    }
    !is_nvme_multipath_child(name)
}

fn is_virtual_container_iface(name: &str) -> bool {
    ["veth", "docker", "br-", "virbr", "cni", "flannel", "cali", "kube-ipvs", "dummy"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn unescape_hex_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 2..i + 4]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn format_media_type(name: &str, rota: &str, tran: &str) -> String {
    let t = tran.trim().to_ascii_lowercase();
    let is_hdd = rota.trim() == "1";
    let label = if is_hdd { "HDD" } else { "SSD" };
    let bus = if t == "nvme" || name.starts_with("nvme") {
        "NVMe"
    } else if t == "sata" || t == "ata" {
        "SATA"
    } else if t == "usb" {
        "USB"
    } else if t == "sas" {
        "SAS"
    } else if t == "virtio" {
        "VirtIO"
    } else {
        ""
    };
    if bus.is_empty() {
        label.to_owned()
    } else {
        format!("{label} ({bus})")
    }
}

fn parse_static_probe(output: &str) -> Result<StaticHostInfo, String> {
    let sections = split_sections(output, "LION_TASK_STATIC_V1")?;
    let header = parse_kv_pairs(sections.get("HEADER").map(Vec::as_slice).unwrap_or(&[]));
    let uid = header
        .get("uid")
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or("无法读取当前用户 UID")?;
    let username = header
        .get("user")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| uid.to_string());
    let page_size = header
        .get("page")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(4096);
    let has_python3 = header.get("py3").is_some_and(|v| v == "1");
    let hide_pid = header.get("hidepid").is_some_and(|v| v == "1");
    let header_logical = header
        .get("logical")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);

    // Parse lscpu
    let mut cpu_model = String::new();
    let mut architecture = String::new();
    let mut sockets = None;
    let mut cores_per_socket = None;
    let mut lscpu_cpus = None;
    let mut virtualization = String::new();
    let mut max_speed_mhz = None;
    let mut l1d_cache = String::new();
    let mut l1i_cache = String::new();
    let mut l1_cache = String::new();
    let mut l2_cache = String::new();
    let mut l3_cache = String::new();

    for line in sections.get("LSCPU").map(Vec::as_slice).unwrap_or(&[]) {
        let Some((raw_k, raw_v)) = line.split_once(':') else {
            continue;
        };
        let key = raw_k.trim();
        let val = raw_v.trim();
        if val.is_empty() {
            continue;
        }
        match key {
            "Model name" => cpu_model = val.to_owned(),
            "Architecture" => architecture = val.to_owned(),
            "Socket(s)" => sockets = val.parse::<u32>().ok(),
            "Core(s) per socket" => cores_per_socket = val.parse::<u32>().ok(),
            "CPU(s)" => lscpu_cpus = val.parse::<u32>().ok(),
            "Virtualization" => virtualization = val.to_owned(),
            "CPU max MHz" => max_speed_mhz = val.parse::<f64>().ok().filter(|v| *v > 0.0),
            "L1d cache" => l1d_cache = val.to_owned(),
            "L1i cache" => l1i_cache = val.to_owned(),
            "L1 cache" => l1_cache = val.to_owned(),
            "L2 cache" => l2_cache = val.to_owned(),
            "L3 cache" => l3_cache = val.to_owned(),
            _ => {}
        }
    }

    for line in sections.get("CPUINFO").map(Vec::as_slice).unwrap_or(&[]) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key == "model name" && cpu_model.is_empty() {
                cpu_model = val.to_owned();
            } else if key == "flags" && virtualization.is_empty() {
                let flags: HashSet<&str> = val.split_whitespace().collect();
                if flags.contains("vmx") {
                    virtualization = "VT-x".into();
                } else if flags.contains("svm") {
                    virtualization = "AMD-V".into();
                }
            }
        }
    }

    if l1_cache.is_empty() {
        l1_cache = match (l1d_cache.is_empty(), l1i_cache.is_empty()) {
            (false, false) => format!("{l1d_cache} + {l1i_cache}"),
            (false, true) => l1d_cache,
            (true, false) => l1i_cache,
            (true, true) => String::new(),
        };
    }

    let freq_kv = parse_kv_pairs(sections.get("CPU_FREQ").map(Vec::as_slice).unwrap_or(&[]));
    let base_speed_mhz = freq_kv
        .get("base")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .map(|khz| khz / 1000.0)
        .or_else(|| {
            // Try parsing "@ 2.60GHz" from model name as base speed hint
            let idx = cpu_model.find('@')?;
            let tail = cpu_model[idx + 1..].trim();
            if let Some(ghz) = tail.strip_suffix("GHz").or_else(|| tail.strip_suffix(" GHz")) {
                ghz.trim().parse::<f64>().ok().map(|v| v * 1000.0)
            } else if let Some(mhz) = tail.strip_suffix("MHz").or_else(|| tail.strip_suffix(" MHz")) {
                mhz.trim().parse::<f64>().ok()
            } else {
                None
            }
        });
    if max_speed_mhz.is_none() {
        max_speed_mhz = freq_kv
            .get("max")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .map(|khz| khz / 1000.0);
    }

    let logical_cores = lscpu_cpus
        .filter(|v| *v > 0)
        .or(if header_logical > 0 {
            Some(header_logical)
        } else {
            None
        })
        .unwrap_or(1);
    let physical_cores = match (sockets, cores_per_socket) {
        (Some(s), Some(c)) if s > 0 && c > 0 => Some(s.saturating_mul(c)),
        _ => None,
    };

    // Mount points map: block device -> list of mount points
    let mut parent_map: HashMap<String, String> = HashMap::new();
    let mut raw_mounts: Vec<(String, String)> = Vec::new();
    for line in sections.get("MOUNTS").map(Vec::as_slice).unwrap_or(&[]) {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let pkname = parts.next().unwrap_or("");
        if !pkname.is_empty() && pkname != "-" {
            // If lsblk -rno NAME,PKNAME,MOUNTPOINT has empty PKNAME, mountpoint shifts to column 2.
            if pkname.starts_with('/') {
                raw_mounts.push((name.to_owned(), pkname.to_owned()));
                continue;
            }
            parent_map.insert(name.to_owned(), pkname.to_owned());
        }
        if let Some(mp_raw) = parts.next() {
            let mp = unescape_hex_escapes(mp_raw);
            if mp.starts_with('/') && !mp.starts_with("/snap/") {
                raw_mounts.push((name.to_owned(), mp));
            }
        }
    }
    let mut disk_mounts: HashMap<String, Vec<String>> = HashMap::new();
    for (dev, mp) in raw_mounts {
        let mut root = dev.clone();
        let mut guard = 0;
        while let Some(parent) = parent_map.get(&root) {
            if parent == &root || guard > 8 {
                break;
            }
            root = parent.clone();
            guard += 1;
        }
        let list = disk_mounts.entry(root).or_default();
        if !list.contains(&mp) {
            list.push(mp);
        }
    }

    // Physical disks
    let mut disks = Vec::new();
    for line in sections.get("DISKS").map(Vec::as_slice).unwrap_or(&[]) {
        let kv = parse_lsblk_pairs(line);
        let name = kv.get("NAME").cloned().unwrap_or_default();
        let dtype = kv.get("TYPE").cloned().unwrap_or_default();
        if dtype != "disk" || !is_physical_disk_name(&name) {
            continue;
        }
        let size_bytes = kv
            .get("SIZE")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let rota = kv.get("ROTA").map(String::as_str).unwrap_or("0");
        let tran = kv.get("TRAN").map(String::as_str).unwrap_or("");
        let model = kv.get("MODEL").cloned().unwrap_or_default();
        let media_type = format_media_type(&name, rota, tran);
        let mut mount_points = disk_mounts.remove(&name).unwrap_or_default();
        mount_points.sort();
        disks.push(DiskInfo {
            name,
            model,
            size_bytes,
            media_type,
            mount_points,
        });
    }
    disks.sort_by(|a, b| a.name.cmp(&b.name));

    // Network interfaces
    let mut addr_v4: HashMap<String, Vec<String>> = HashMap::new();
    let mut addr_v6: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_ifaces: Vec<NetInfo> = Vec::new();
    for line in sections.get("NET").map(Vec::as_slice).unwrap_or(&[]) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() >= 6 && cols[0] == "IFACE" {
            let name = cols[1].trim().to_owned();
            if name == "lo" || name.is_empty() {
                continue;
            }
            let state = cols[2].trim().to_ascii_lowercase();
            let speed_mbps = cols[3]
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| *v > 0.0 && v.is_finite());
            let is_wireless = cols[5].trim() == "1";
            all_ifaces.push(NetInfo {
                name,
                state,
                speed_mbps,
                is_wireless,
                ipv4: Vec::new(),
                ipv6: Vec::new(),
            });
        } else if cols.len() >= 4 && cols[0] == "ADDR" {
            let raw_name = cols[1].trim();
            let name = raw_name.split('@').next().unwrap_or(raw_name);
            let family = cols[2].trim();
            let cidr = cols[3].trim();
            let addr = cidr.split('/').next().unwrap_or(cidr).to_owned();
            if family == "inet" {
                addr_v4.entry(name.to_owned()).or_default().push(addr);
            } else if family == "inet6" {
                addr_v6.entry(name.to_owned()).or_default().push(addr);
            }
        }
    }
    for iface in &mut all_ifaces {
        iface.ipv4 = addr_v4.remove(&iface.name).unwrap_or_default();
        iface.ipv6 = addr_v6.remove(&iface.name).unwrap_or_default();
    }
    let active_ifaces: Vec<NetInfo> = all_ifaces
        .iter()
        .filter(|i| !is_virtual_container_iface(&i.name) && (i.state == "up" || !i.ipv4.is_empty()))
        .cloned()
        .collect();
    let mut networks = if active_ifaces.is_empty() {
        all_ifaces
            .into_iter()
            .filter(|i| !is_virtual_container_iface(&i.name))
            .collect()
    } else {
        active_ifaces
    };
    networks.sort_by(|a, b| a.name.cmp(&b.name));

    let mut passwd_users = HashMap::new();
    for line in sections.get("PASSWD").map(Vec::as_slice).unwrap_or(&[]) {
        if let Some((u, n)) = line.split_once('\t') {
            if let Ok(parsed_uid) = u.trim().parse::<u32>() {
                let name = n.trim();
                if !name.is_empty() {
                    passwd_users.insert(parsed_uid, name.to_owned());
                }
            }
        }
    }

    Ok(StaticHostInfo {
        uid,
        username,
        page_size,
        has_python3,
        hide_pid,
        cpu_model,
        architecture,
        sockets,
        physical_cores,
        logical_cores,
        virtualization,
        base_speed_mhz,
        max_speed_mhz,
        l1_cache,
        l2_cache,
        l3_cache,
        disks,
        networks,
        passwd_users,
    })
}

fn parse_dynamic_sample(output: &str, host: &StaticHostInfo) -> Result<RawSample, String> {
    let sections = split_sections(output, "LION_TASK_SAMPLE_V1")?;
    let mono_ms = sections
        .get("TIME")
        .and_then(|v| v.first())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or_else(now_ms);

    let mode_cols: Vec<&str> = sections
        .get("MODE")
        .and_then(|v| v.first())
        .map(|s| s.split('\t').collect())
        .unwrap_or_default();
    let mode_python = mode_cols.first().is_some_and(|v| *v == "python3");
    let has_ss = mode_cols.get(1).is_some_and(|v| *v == "1");

    let mut cpu_agg = CpuTicks::default();
    let mut cpu_cores = Vec::new();
    for line in sections.get("CPU").map(Vec::as_slice).unwrap_or(&[]) {
        let Some((label, ticks)) = CpuTicks::from_line(line) else {
            continue;
        };
        if label == "cpu" {
            cpu_agg = ticks;
        } else if let Some(idx) = label.strip_prefix("cpu").and_then(|s| s.parse::<u32>().ok()) {
            cpu_cores.push((idx, ticks));
        }
    }
    cpu_cores.sort_by_key(|(idx, _)| *idx);

    let sys_kv = parse_kv_pairs(sections.get("SYS").map(Vec::as_slice).unwrap_or(&[]));
    let uptime_sec = sys_kv
        .get("uptime")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let mut load_avg = [0.0; 3];
    let mut running_threads = 0u64;
    let mut total_threads = 0u64;
    if let Some(la) = sys_kv.get("loadavg") {
        let cols: Vec<&str> = la.split_whitespace().collect();
        for idx in 0..3 {
            if let Some(v) = cols.get(idx).and_then(|s| s.parse::<f64>().ok()) {
                load_avg[idx] = v;
            }
        }
        if let Some(rt) = cols.get(3) {
            if let Some((r, t)) = rt.split_once('/') {
                running_threads = r.parse::<u64>().unwrap_or(0);
                total_threads = t.parse::<u64>().unwrap_or(0);
            }
        }
    }
    let handles = sys_kv
        .get("filenr")
        .and_then(|v| v.split_whitespace().next())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let current_speed_mhz = sys_kv
        .get("freq_mhz")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0 && v.is_finite());

    let mut mem = HashMap::new();
    for line in sections.get("MEM").map(Vec::as_slice).unwrap_or(&[]) {
        if let Some((k, v)) = line.split_once('\t') {
            if let Ok(kb) = v.trim().parse::<u64>() {
                mem.insert(k.trim().to_owned(), kb.saturating_mul(1024));
            }
        }
    }

    let mut disks = HashMap::new();
    for line in sections.get("DISK").map(Vec::as_slice).unwrap_or(&[]) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 9 {
            continue;
        }
        let name = cols[0].trim();
        if name.is_empty() {
            continue;
        }
        disks.insert(
            name.to_owned(),
            DiskRaw {
                reads: cols[1].parse().unwrap_or(0),
                sectors_read: cols[2].parse().unwrap_or(0),
                read_ms: cols[3].parse().unwrap_or(0),
                writes: cols[4].parse().unwrap_or(0),
                sectors_written: cols[5].parse().unwrap_or(0),
                write_ms: cols[6].parse().unwrap_or(0),
                in_progress: cols[7].parse().unwrap_or(0),
                io_ms: cols[8].parse().unwrap_or(0),
            },
        );
    }

    let mut nets = HashMap::new();
    for line in sections.get("NET").map(Vec::as_slice).unwrap_or(&[]) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 3 {
            continue;
        }
        let name = cols[0].trim();
        if name.is_empty() {
            continue;
        }
        nets.insert(
            name.to_owned(),
            NetRaw {
                rx_bytes: cols[1].parse().unwrap_or(0),
                tx_bytes: cols[2].parse().unwrap_or(0),
            },
        );
    }

    let mut mount_usages = Vec::new();
    for line in sections.get("MOUNT_USAGE").map(Vec::as_slice).unwrap_or(&[]) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 5 {
            continue;
        }
        let path = cols[0].trim();
        let dev_id = cols[1].trim();
        if path.is_empty() || dev_id.is_empty() {
            continue;
        }
        let Ok(total_bytes) = cols[2].trim().parse::<u64>() else {
            continue;
        };
        if total_bytes == 0 {
            continue;
        }
        let used_bytes = cols[3].trim().parse::<u64>().unwrap_or(0);
        let avail_bytes = cols[4].trim().parse::<u64>().unwrap_or(0);
        mount_usages.push(MountUsageRaw {
            path: path.to_owned(),
            dev_id: dev_id.to_owned(),
            total_bytes,
            used_bytes,
            avail_bytes,
        });
    }

    let mut protected_pids = HashSet::new();
    for line in sections.get("PROTECTED").map(Vec::as_slice).unwrap_or(&[]) {
        if let Ok(p) = line.trim().parse::<u32>() {
            protected_pids.insert(p);
        }
    }

    let mut procs = Vec::new();
    for line in sections.get("PROC").map(Vec::as_slice).unwrap_or(&[]) {
        let cols: Vec<&str> = line.splitn(14, '\t').collect();
        if cols.len() < 14 {
            continue;
        }
        let Ok(pid) = cols[0].parse::<u32>() else {
            continue;
        };
        let ppid = cols[1].parse::<u32>().unwrap_or(0);
        let Ok(uid) = cols[2].parse::<u32>() else {
            continue;
        };
        let raw_user = cols[3].trim();
        let username = if !raw_user.is_empty() && raw_user != uid.to_string() {
            raw_user.to_owned()
        } else {
            host.passwd_users
                .get(&uid)
                .cloned()
                .unwrap_or_else(|| uid.to_string())
        };
        let state = cols[4].trim().to_owned();
        let threads = cols[5].parse::<u32>().unwrap_or(1);
        let utime = cols[6].parse::<u64>().unwrap_or(0);
        let stime = cols[7].parse::<u64>().unwrap_or(0);
        let start_ticks = cols[8].parse::<u64>().unwrap_or(0);
        let rss_pages = cols[9].parse::<u64>().unwrap_or(0);
        // Double-enforce: never keep io counters for another user even if somehow present.
        let (io_read_bytes, io_write_bytes) = if uid == host.uid {
            (
                cols[10].trim().parse::<u64>().ok(),
                cols[11].trim().parse::<u64>().ok(),
            )
        } else {
            (None, None)
        };
        let name = cols[12].trim().to_owned();
        let command = cols[13].trim().to_owned();
        procs.push(ProcRaw {
            pid,
            ppid,
            uid,
            username,
            state,
            threads,
            utime,
            stime,
            start_ticks,
            rss_pages,
            io_read_bytes,
            io_write_bytes,
            name,
            command,
        });
    }

    let own_pids: HashSet<u32> = procs
        .iter()
        .filter(|p| p.uid == host.uid)
        .map(|p| p.pid)
        .collect();
    let mut sockets = HashMap::new();
    for line in sections.get("SOCK").map(Vec::as_slice).unwrap_or(&[]) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 5 {
            continue;
        }
        let Ok(pid) = cols[0].parse::<u32>() else {
            continue;
        };
        if !own_pids.contains(&pid) {
            continue;
        }
        let local = cols[1].trim().to_owned();
        let peer = cols[2].trim().to_owned();
        let bs = cols[3].parse::<u64>().unwrap_or(0);
        let br = cols[4].parse::<u64>().unwrap_or(0);
        let entry: &mut u64 = sockets.entry((pid, local, peer)).or_insert(0);
        *entry = entry.saturating_add(bs.saturating_add(br));
    }

    Ok(RawSample {
        mono_ms,
        mode_python,
        has_ss,
        cpu_agg,
        cpu_cores,
        uptime_sec,
        load_avg,
        running_threads,
        total_threads,
        handles,
        current_speed_mhz,
        mem,
        disks,
        mount_usages,
        nets,
        protected_pids,
        procs,
        sockets,
    })
}

fn cpu_pct(curr: CpuTicks, prev: CpuTicks) -> (f64, f64) {
    let dt = curr.total.saturating_sub(prev.total);
    if dt == 0 {
        return (0.0, 0.0);
    }
    let di = curr.idle.saturating_sub(prev.idle);
    let dk = curr.kernel.saturating_sub(prev.kernel);
    let busy = dt.saturating_sub(di);
    let total_pct = (busy as f64 / dt as f64 * 100.0).clamp(0.0, 100.0);
    let kernel_pct = (dk as f64 / dt as f64 * 100.0).clamp(0.0, total_pct);
    (
        (total_pct * 10.0).round() / 10.0,
        (kernel_pct * 10.0).round() / 10.0,
    )
}

fn round1(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        0.0
    }
}

fn build_snapshot(
    state: &mut SamplerState,
    host: &StaticHostInfo,
    raw: RawSample,
    wall_now_ms: u64,
) -> Value {
    let dt_ms = state
        .prev
        .as_ref()
        .map(|p| raw.mono_ms.saturating_sub(p.mono_ms))
        .unwrap_or(0);
    let dt_sec = if dt_ms > 0 {
        dt_ms as f64 / 1000.0
    } else {
        0.0
    };
    let has_prev = state.prev.is_some() && dt_ms > 0;

    // CPU total + kernel
    let (total_cpu_pct, kernel_cpu_pct) = if has_prev {
        cpu_pct(raw.cpu_agg, state.prev.as_ref().unwrap().cpu_agg)
    } else {
        (0.0, 0.0)
    };
    let total_cpu_delta = if has_prev {
        raw.cpu_agg
            .total
            .saturating_sub(state.prev.as_ref().unwrap().cpu_agg.total)
    } else {
        0
    };
    if has_prev {
        push_history(&mut state.history.cpu_total, total_cpu_pct);
        push_history(&mut state.history.cpu_kernel, kernel_cpu_pct);
    }

    // Per-core CPU utilization (Windows normalized style: each core 0-100%)
    let mut per_core_json = Vec::with_capacity(raw.cpu_cores.len());
    for &(idx, ticks) in &raw.cpu_cores {
        let pct = if has_prev {
            state
                .prev
                .as_ref()
                .and_then(|p| p.cpu_cores.get(&idx).copied())
                .map(|prev_t| cpu_pct(ticks, prev_t).0)
                .unwrap_or(0.0)
        } else {
            0.0
        };
        let hist = state.history.cores.entry(idx).or_default();
        if has_prev {
            push_history(hist, pct);
        }
        per_core_json.push(json!({
            "index": idx,
            "utilization": pct,
            "history": history_vec(hist),
        }));
    }

    // Memory
    let mem_total = *raw.mem.get("MemTotal").unwrap_or(&0);
    let mem_free = *raw.mem.get("MemFree").unwrap_or(&0);
    let mem_avail = *raw
        .mem
        .get("MemAvailable")
        .unwrap_or(&mem_free);
    let mem_used = mem_total.saturating_sub(mem_avail);
    let mem_pct = if mem_total > 0 {
        round1((mem_used as f64 / mem_total as f64 * 100.0).clamp(0.0, 100.0))
    } else {
        0.0
    };
    let buffers = *raw.mem.get("Buffers").unwrap_or(&0);
    let cached = *raw.mem.get("Cached").unwrap_or(&0);
    let slab_reclaim = *raw.mem.get("SReclaimable").unwrap_or(&0);
    let slab_unreclaim = *raw.mem.get("SUnreclaim").unwrap_or(&0);
    let mem_cached = buffers.saturating_add(cached).saturating_add(slab_reclaim);
    let committed = *raw.mem.get("Committed_AS").unwrap_or(&0);
    let commit_limit = *raw.mem.get("CommitLimit").unwrap_or(&0);
    let swap_total = *raw.mem.get("SwapTotal").unwrap_or(&0);
    let swap_free = *raw.mem.get("SwapFree").unwrap_or(&0);
    let swap_used = swap_total.saturating_sub(swap_free);
    push_history(&mut state.history.mem_percent, mem_pct);

    // Physical Disks
    let mut disk_max_pct = 0.0f64;
    let mut disks_json = Vec::with_capacity(host.disks.len());
    for info in &host.disks {
        let curr = raw.disks.get(&info.name);
        let prev = state
            .prev
            .as_ref()
            .and_then(|p| p.disks.get(&info.name));
        let (active_pct, read_bps, write_bps, avg_resp_ms, queue_depth) =
            match (curr, prev, has_prev) {
                (Some(c), Some(p), true) => {
                    let dio = c.io_ms.saturating_sub(p.io_ms);
                    let active = round1((dio as f64 / dt_ms as f64 * 100.0).clamp(0.0, 100.0));
                    let dr_bytes = c.sectors_read.saturating_sub(p.sectors_read) as f64 * 512.0;
                    let dw_bytes =
                        c.sectors_written.saturating_sub(p.sectors_written) as f64 * 512.0;
                    let dr_ops = c.reads.saturating_sub(p.reads);
                    let dw_ops = c.writes.saturating_sub(p.writes);
                    let d_ops = dr_ops.saturating_add(dw_ops);
                    let d_wait_ms = c
                        .read_ms
                        .saturating_sub(p.read_ms)
                        .saturating_add(c.write_ms.saturating_sub(p.write_ms));
                    let avg_resp = if d_ops > 0 {
                        round1(d_wait_ms as f64 / d_ops as f64)
                    } else {
                        0.0
                    };
                    (
                        active,
                        dr_bytes / dt_sec,
                        dw_bytes / dt_sec,
                        avg_resp,
                        c.in_progress,
                    )
                }
                (Some(c), _, _) => (0.0, 0.0, 0.0, 0.0, c.in_progress),
                _ => (0.0, 0.0, 0.0, 0.0, 0),
            };
        if active_pct > disk_max_pct {
            disk_max_pct = active_pct;
        }
        let hist = state
            .history
            .disks
            .entry(info.name.clone())
            .or_default();
        if has_prev {
            push_history(&mut hist.active, active_pct);
            push_history(&mut hist.read_bps, read_bps);
            push_history(&mut hist.write_bps, write_bps);
        }
        let mut seen_mount_devs = HashSet::new();
        let mut fs_total_bytes = 0u64;
        let mut fs_used_bytes = 0u64;
        let mut fs_avail_bytes = 0u64;
        let mut disk_mount_usages = Vec::new();
        let mut sorted_mps: Vec<&String> = info.mount_points.iter().collect();
        sorted_mps.sort_by_key(|mp| (mp.len(), mp.as_str()));
        for mp in sorted_mps {
            if let Some(mu) = raw.mount_usages.iter().find(|m| &m.path == mp) {
                if seen_mount_devs.insert(mu.dev_id.as_str()) {
                    fs_total_bytes = fs_total_bytes.saturating_add(mu.total_bytes);
                    fs_used_bytes = fs_used_bytes.saturating_add(mu.used_bytes);
                    fs_avail_bytes = fs_avail_bytes.saturating_add(mu.avail_bytes);
                    let pct = round1((mu.used_bytes as f64 / mu.total_bytes as f64 * 100.0).clamp(0.0, 100.0));
                    disk_mount_usages.push(json!({
                        "path": mu.path,
                        "totalBytes": mu.total_bytes,
                        "usedBytes": mu.used_bytes,
                        "availableBytes": mu.avail_bytes,
                        "usagePercent": pct,
                    }));
                }
            }
        }
        let (fs_total_json, fs_used_json, fs_avail_json, usage_pct_json) = if fs_total_bytes > 0 {
            let pct = round1((fs_used_bytes as f64 / fs_total_bytes as f64 * 100.0).clamp(0.0, 100.0));
            (json!(fs_total_bytes), json!(fs_used_bytes), json!(fs_avail_bytes), json!(pct))
        } else {
            (Value::Null, Value::Null, Value::Null, Value::Null)
        };
        disks_json.push(json!({
            "name": info.name,
            "model": info.model,
            "mediaType": info.media_type,
            "sizeBytes": info.size_bytes,
            "fsTotalBytes": fs_total_json,
            "usedBytes": fs_used_json,
            "availableBytes": fs_avail_json,
            "usagePercent": usage_pct_json,
            "mountUsages": disk_mount_usages,
            "mountPoints": info.mount_points,
            "activePercent": active_pct,
            "readBytesPerSec": read_bps.round(),
            "writeBytesPerSec": write_bps.round(),
            "avgResponseMs": avg_resp_ms,
            "queueDepth": queue_depth,
            "activeHistory": history_vec(&hist.active),
            "readHistory": history_vec(&hist.read_bps),
            "writeHistory": history_vec(&hist.write_bps),
        }));
    }

    // Active Networks
    let mut total_net_bps = 0.0f64;
    let mut total_link_capacity_bps = 0.0f64;
    let mut nets_json = Vec::with_capacity(host.networks.len());
    for info in &host.networks {
        let curr = raw.nets.get(&info.name);
        let prev = state
            .prev
            .as_ref()
            .and_then(|p| p.nets.get(&info.name));
        let (rx_bps, tx_bps, rx_total, tx_total) = match (curr, prev, has_prev) {
            (Some(c), Some(p), true) => (
                c.rx_bytes.saturating_sub(p.rx_bytes) as f64 / dt_sec,
                c.tx_bytes.saturating_sub(p.tx_bytes) as f64 / dt_sec,
                c.rx_bytes,
                c.tx_bytes,
            ),
            (Some(c), _, _) => (0.0, 0.0, c.rx_bytes, c.tx_bytes),
            _ => (0.0, 0.0, 0, 0),
        };
        total_net_bps += rx_bps + tx_bps;
        total_link_capacity_bps +=
            info.speed_mbps.unwrap_or(DEFAULT_LINK_SPEED_MBPS) * 1_000_000.0 / 8.0;
        let hist = state
            .history
            .nets
            .entry(info.name.clone())
            .or_default();
        if has_prev {
            push_history(&mut hist.rx_bps, rx_bps);
            push_history(&mut hist.tx_bps, tx_bps);
        }
        nets_json.push(json!({
            "name": info.name,
            "state": info.state,
            "speedMbps": info.speed_mbps,
            "isWireless": info.is_wireless,
            "ipv4": info.ipv4,
            "ipv6": info.ipv6,
            "rxBytesPerSec": rx_bps.round(),
            "txBytesPerSec": tx_bps.round(),
            "rxTotalBytes": rx_total,
            "txTotalBytes": tx_total,
            "rxHistory": history_vec(&hist.rx_bps),
            "txHistory": history_vec(&hist.tx_bps),
        }));
    }
    let net_pct = if total_link_capacity_bps > 0.0 {
        round1((total_net_bps / total_link_capacity_bps * 100.0).clamp(0.0, 100.0))
    } else {
        0.0
    };

    // Per-process socket byte deltas (strictly current user only)
    let mut own_net_bps: HashMap<u32, f64> = HashMap::new();
    if has_prev && raw.has_ss {
        if let Some(prev) = state.prev.as_ref() {
            for (key, &curr_bytes) in &raw.sockets {
                if let Some(&prev_bytes) = prev.sockets.get(key) {
                    let delta = curr_bytes.saturating_sub(prev_bytes) as f64 / dt_sec;
                    *own_net_bps.entry(key.0).or_insert(0.0) += delta;
                }
            }
        }
    }

    // Processes
    let mut next_prev_procs: HashMap<(u32, u64), (u64, Option<u64>)> =
        HashMap::with_capacity(raw.procs.len());
    let mut cached_procs: HashMap<u32, CachedProc> = HashMap::with_capacity(raw.procs.len());
    let mut procs_json = Vec::with_capacity(raw.procs.len());
    let mut sum_threads = 0u64;

    for p in &raw.procs {
        sum_threads = sum_threads.saturating_add(p.threads as u64);
        let is_own = p.uid == host.uid;
        let protected = raw.protected_pids.contains(&p.pid);
        let proc_ticks = p.utime.saturating_add(p.stime);
        let io_total = if is_own {
            match (p.io_read_bytes, p.io_write_bytes) {
                (Some(r), Some(w)) => Some(r.saturating_add(w)),
                (Some(r), None) => Some(r),
                (None, Some(w)) => Some(w),
                (None, None) => None,
            }
        } else {
            None
        };

        let prev_entry = state
            .prev
            .as_ref()
            .and_then(|prev| prev.procs.get(&(p.pid, p.start_ticks)).copied());

        // Windows-style system-wide normalized CPU % (0..100, sum across procs ≈ total CPU %)
        let cpu_percent = if total_cpu_delta > 0 {
            if let Some((prev_ticks, _)) = prev_entry {
                let d_proc = proc_ticks.saturating_sub(prev_ticks);
                round1((d_proc as f64 / total_cpu_delta as f64 * 100.0).clamp(0.0, 100.0))
            } else {
                0.0
            }
        } else {
            0.0
        };

        let memory_bytes = p.rss_pages.saturating_mul(host.page_size);

        // STRICT RULE: non-owned processes MUST always report null for disk & net rates.
        let disk_bps = if is_own {
            match (io_total, prev_entry.and_then(|(_, pio)| pio), has_prev) {
                (Some(curr_io), Some(prev_io), true) => {
                    Some((curr_io.saturating_sub(prev_io) as f64 / dt_sec).round())
                }
                (Some(_), _, _) => Some(0.0),
                _ => None,
            }
        } else {
            None
        };

        let net_bps = if is_own && raw.has_ss {
            Some(own_net_bps.get(&p.pid).copied().unwrap_or(0.0).round())
        } else {
            None
        };

        let can_stop = is_own && !protected && p.pid > 1 && p.start_ticks > 0;
        next_prev_procs.insert((p.pid, p.start_ticks), (proc_ticks, io_total));
        cached_procs.insert(
            p.pid,
            CachedProc {
                uid: p.uid,
                username: p.username.clone(),
                name: p.name.clone(),
                command: p.command.clone(),
                start_ticks: p.start_ticks,
                is_own,
                protected,
            },
        );

        procs_json.push(json!({
            "pid": p.pid,
            "ppid": p.ppid,
            "uid": p.uid,
            "username": p.username,
            "name": p.name,
            "command": p.command,
            "state": p.state,
            "threads": p.threads,
            "startTicks": p.start_ticks.to_string(),
            "isOwn": is_own,
            "protected": protected,
            "canStop": can_stop,
            "cpuPercent": cpu_percent,
            "memoryBytes": memory_bytes,
            "diskBytesPerSec": disk_bps,
            "netBytesPerSec": net_bps,
        }));
    }

    // Update sampler state
    let logical_cores = if raw.cpu_cores.is_empty() {
        host.logical_cores
    } else {
        raw.cpu_cores.len() as u32
    };
    state.sample_count = state.sample_count.saturating_add(1);
    state.last_sample_at = wall_now_ms;
    state.last_processes = cached_procs;
    state.prev = Some(PrevCounters {
        mono_ms: raw.mono_ms,
        cpu_agg: raw.cpu_agg,
        cpu_cores: raw.cpu_cores.into_iter().collect(),
        disks: raw.disks,
        nets: raw.nets,
        procs: next_prev_procs,
        sockets: raw.sockets,
    });

    let thread_count = if raw.total_threads > 0 {
        raw.total_threads
    } else {
        sum_threads
    };

    json!({
        "sampledAt": wall_now_ms,
        "sampleCount": state.sample_count,
        "currentUid": host.uid,
        "currentUser": host.username,
        "hidePid": host.hide_pid,
        "collectorMode": if raw.mode_python { "python3" } else { "fallback" },
        "perProcessNetAvailable": raw.has_ss,
        "summary": {
            "cpuPercent": total_cpu_pct,
            "memoryPercent": mem_pct,
            "memoryUsedBytes": mem_used,
            "memoryTotalBytes": mem_total,
            "diskPercent": disk_max_pct,
            "netPercent": net_pct,
            "netBytesPerSec": total_net_bps.round(),
            "processCount": procs_json.len(),
        },
        "processes": procs_json,
        "performance": {
            "cpu": {
                "model": host.cpu_model,
                "architecture": host.architecture,
                "utilization": total_cpu_pct,
                "kernelUtilization": kernel_cpu_pct,
                "currentSpeedMhz": raw.current_speed_mhz,
                "baseSpeedMhz": host.base_speed_mhz,
                "maxSpeedMhz": host.max_speed_mhz,
                "sockets": host.sockets,
                "physicalCores": host.physical_cores,
                "logicalCores": logical_cores,
                "virtualization": host.virtualization,
                "l1Cache": host.l1_cache,
                "l2Cache": host.l2_cache,
                "l3Cache": host.l3_cache,
                "processes": procs_json.len(),
                "threads": thread_count,
                "runningThreads": raw.running_threads,
                "handles": raw.handles,
                "uptimeSeconds": raw.uptime_sec,
                "loadAvg": raw.load_avg,
                "history": history_vec(&state.history.cpu_total),
                "kernelHistory": history_vec(&state.history.cpu_kernel),
                "perCore": per_core_json,
            },
            "memory": {
                "totalBytes": mem_total,
                "usedBytes": mem_used,
                "availableBytes": mem_avail,
                "cachedBytes": mem_cached,
                "buffersBytes": buffers,
                "committedBytes": committed,
                "commitLimitBytes": commit_limit,
                "slabReclaimableBytes": slab_reclaim,
                "slabUnreclaimableBytes": slab_unreclaim,
                "swapTotalBytes": swap_total,
                "swapUsedBytes": swap_used,
                "utilization": mem_pct,
                "history": history_vec(&state.history.mem_percent),
            },
            "disks": disks_json,
            "networks": nets_json,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::CommandOutput;
    use async_trait::async_trait;

    const FIXTURE_STATIC: &str = concat!(
        r#"LION_TASK_STATIC_V1
===HEADER===
uid	1006
user	dzj
clk	100
page	4096
py3	1
ss	1
hidepid	0
logical	4
===LSCPU===
Architecture: x86_64
CPU(s): 4
Thread(s) per core: 2
Core(s) per socket: 2
Socket(s): 1
Model name: Intel(R) Xeon(R) Platinum 8368Q CPU @ 2.60GHz
CPU max MHz: 3700.0000
L1d cache: 64 KiB
L1i cache: 64 KiB
L2 cache: 2 MiB
L3 cache: 8 MiB
===CPUINFO===
model name	: Intel(R) Xeon(R) Platinum 8368Q CPU @ 2.60GHz
flags		: fpu vmx aes
===CPU_FREQ===
"#,
        "base\t\n",
        r#"max	3700000
===DISKS===
NAME="loop0" TYPE="loop" SIZE="4096" ROTA="0" TRAN="" MODEL=""
NAME="nvme1c1n1" TYPE="disk" SIZE="1600000000000" ROTA="0" TRAN="nvme" MODEL="FAKE"
NAME="nvme1n1" TYPE="disk" SIZE="1600321314816" ROTA="0" TRAN="nvme" MODEL="SAMSUNG MZPLL"
NAME="sda" TYPE="disk" SIZE="18000207937536" ROTA="1" TRAN="sata" MODEL="WDC WUH721818"
===MOUNTS===
"#,
        "nvme1n1  \n",
        r#"nvme1n1p2 nvme1n1 /
sda  /data1_hdd
===NET===
IFACE	lo	unknown		772	0
IFACE	eno10	up	1000	1	0
IFACE	eno11	down	-1	1	0
ADDR	eno10	inet	222.195.7.200/24
ADDR	eno10	inet6	fe80::1/64
===PASSWD===
1006	dzj
1010	zyan
===END===
"#,
    );

    fn sample_fixture(
        mono_ms: u64,
        agg_busy: u64,
        agg_idle: u64,
        own_utime: u64,
        own_io_r: u64,
        own_sock_bytes: u64,
        other_utime: u64,
        disk_io_ms: u64,
        disk_sec_r: u64,
        net_rx: u64,
        net_tx: u64,
    ) -> String {
        format!(
            r#"LION_TASK_SAMPLE_V1
===TIME===
{mono_ms}
===MODE===
python3	1
===CPU===
cpu  {agg_busy} 0 100 {agg_idle} 0 0 0 0
cpu0 {c0} 0 25 {i0} 0 0 0 0
cpu1 {c1} 0 25 {i1} 0 0 0 0
===SYS===
uptime	12345.67
loadavg	1.50 1.25 1.00 3/200 9999
filenr	1234	0	999999
freq_mhz	2600.0
===MEM===
MemTotal	1048576
MemFree	262144
MemAvailable	524288
Buffers	32768
Cached	131072
SReclaimable	16384
SUnreclaim	8192
Committed_AS	400000
CommitLimit	1048576
SwapTotal	524288
SwapFree	262144
===DISK===
nvme1n1	10	{disk_sec_r}	20	5	100	10	1	{disk_io_ms}
sda	1	0	1	0	0	0	0	0
===NET===
eno10	{net_rx}	{net_tx}
===PROTECTED===
500
===PROC===
500	1	1006	dzj	S	1	10	0	111	1000	0	0	sshd	/usr/sbin/sshd
600	500	1006	dzj	R	4	{own_utime}	0	222	4096	{own_io_r}	0	python3	python3 train.py
700	1	1010	zyan	R	2	{other_utime}	0	333	8192	99999	88888	python3	python3 other.py
===SOCK===
600	222.195.7.200:50000	1.2.3.4:443	{own_sock_bytes}	0
700	222.195.7.200:50001	5.6.7.8:443	99999	99999
===END===
"#,
            c0 = agg_busy / 2,
            i0 = agg_idle / 2,
            c1 = agg_busy / 2,
            i1 = agg_idle / 2,
        )
    }

    struct FakeExec {
        outputs: AsyncMutex<VecDeque<String>>,
        commands: AsyncMutex<Vec<String>>,
    }

    #[async_trait]
    impl Executor for FakeExec {
        async fn exec(&self, command: &str, _timeout: Duration, _max_output: usize) -> Result<CommandOutput, String> {
            self.commands.lock().await.push(command.to_owned());
            let stdout = self
                .outputs
                .lock()
                .await
                .pop_front()
                .unwrap_or_default();
            Ok(CommandOutput {
                stdout,
                stderr: String::new(),
                exit_code: Some(0),
            })
        }
    }

    #[test]
    fn static_probe_filters_loop_nvme_multipath_and_down_ifaces() {
        let host = parse_static_probe(FIXTURE_STATIC).unwrap();
        assert_eq!(host.uid, 1006);
        assert_eq!(host.username, "dzj");
        assert_eq!(host.logical_cores, 4);
        assert_eq!(host.physical_cores, Some(2));
        assert_eq!(host.virtualization, "VT-x");
        assert_eq!(host.l1_cache, "64 KiB + 64 KiB");
        assert_eq!(host.base_speed_mhz, Some(2600.0));
        assert_eq!(host.max_speed_mhz, Some(3700.0));
        let disk_names: Vec<_> = host.disks.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(disk_names, vec!["nvme1n1", "sda"]);
        assert_eq!(host.disks[0].media_type, "SSD (NVMe)");
        assert_eq!(host.disks[0].mount_points, vec!["/"]);
        assert_eq!(host.disks[1].media_type, "HDD (SATA)");
        assert_eq!(host.disks[1].mount_points, vec!["/data1_hdd"]);
        assert_eq!(host.networks.len(), 1);
        assert_eq!(host.networks[0].name, "eno10");
        assert_eq!(host.networks[0].ipv4, vec!["222.195.7.200"]);
    }

    #[test]
    fn static_and_dynamic_scripts_never_use_sudo() {
        assert!(!STATIC_PROBE_COMMAND.contains("sudo"));
        assert!(!DYNAMIC_PYTHON_COMMAND.contains("sudo"));
        assert!(!DYNAMIC_FALLBACK_COMMAND.contains("sudo"));
    }

    #[tokio::test]
    async fn deltas_normalize_cpu_and_hide_other_user_io_and_net() {
        let exec = Arc::new(FakeExec {
            outputs: AsyncMutex::new(VecDeque::from([
                FIXTURE_STATIC.to_owned(),
                sample_fixture(1000, 100, 300, 10, 1000, 500, 20, 100, 1000, 1000, 500),
                sample_fixture(2000, 200, 600, 60, 2048 + 1000, 1500, 70, 350, 3000, 11000, 2500),
            ])),
            commands: AsyncMutex::new(Vec::new()),
        });
        let tm = TaskManager::new(exec.clone());
        let first = tm.sample().await.unwrap();
        assert_eq!(first["sampleCount"], 1);
        let second = tm.sample().await.unwrap();
        assert_eq!(second["sampleCount"], 2);
        // No GPU field exists in performance module
        assert!(second["performance"].get("gpu").is_none());
        assert!(second["performance"].get("gpus").is_none());
        // Total CPU: delta busy=100, total=400 -> 25.0%
        assert_eq!(second["summary"]["cpuPercent"], 25.0);
        // Disk active: 250ms / 1000ms = 25.0%
        assert_eq!(second["summary"]["diskPercent"], 25.0);
        assert_eq!(second["performance"]["disks"][0]["readBytesPerSec"], 1024000.0);
        // Net: rx=10000, tx=2000 bytes/sec
        assert_eq!(second["performance"]["networks"][0]["rxBytesPerSec"], 10000.0);
        assert_eq!(second["performance"]["networks"][0]["txBytesPerSec"], 2000.0);
        // Processes:
        let procs = second["processes"].as_array().unwrap();
        let own = procs.iter().find(|p| p["pid"] == 600).unwrap();
        let other = procs.iter().find(|p| p["pid"] == 700).unwrap();
        let sshd = procs.iter().find(|p| p["pid"] == 500).unwrap();
        assert_eq!(own["cpuPercent"], 12.5); // 50 / 400 = 12.5%
        assert_eq!(own["diskBytesPerSec"], 2048.0);
        assert_eq!(own["netBytesPerSec"], 1000.0);
        assert_eq!(own["isOwn"], true);
        assert_eq!(own["canStop"], true);
        // Other user MUST have null disk/net and cannot be stopped
        assert_eq!(other["cpuPercent"], 12.5);
        assert!(other["diskBytesPerSec"].is_null());
        assert!(other["netBytesPerSec"].is_null());
        assert_eq!(other["isOwn"], false);
        assert_eq!(other["canStop"], false);
        // Protected SSH ancestor cannot be stopped
        assert_eq!(sshd["isOwn"], true);
        assert_eq!(sshd["protected"], true);
        assert_eq!(sshd["canStop"], false);
        // Per-core history
        assert_eq!(second["performance"]["cpu"]["perCore"].as_array().unwrap().len(), 2);
        assert_eq!(second["performance"]["cpu"]["perCore"][0]["utilization"], 25.0);
        // Static probe ran only once across 2 samples
        assert_eq!(exec.commands.lock().await.len(), 3);
    }

    #[tokio::test]
    async fn stop_flow_blocks_other_users_protected_and_reused_tokens() {
        let exec = Arc::new(FakeExec {
            outputs: AsyncMutex::new(VecDeque::from([
                FIXTURE_STATIC.to_owned(),
                sample_fixture(1000, 100, 300, 10, 0, 0, 0, 0, 0, 0, 0),
                "LION_GPU_PROCESSES_V1\t1006\nPROCESS\t600\t1006\tdzj\t30\t222\nEND\n".to_owned(),
                "LION_GPU_SIGNAL_SENT\n".to_owned(),
            ])),
            commands: AsyncMutex::new(Vec::new()),
        });
        let tm = TaskManager::new(exec.clone());
        tm.sample().await.unwrap();
        // Other user refused locally without issuing any extra SSH command
        assert_eq!(
            tm.prepare_stop(&json!(700), "333").await.unwrap_err(),
            "无法关闭其他用户的进程"
        );
        // Protected SSH ancestor refused locally
        assert_eq!(
            tm.prepare_stop(&json!(500), "111").await.unwrap_err(),
            "不能结束当前 SSH 连接进程"
        );
        // Invalid pid refused
        assert!(tm.prepare_stop(&json!(1), "0").await.is_err());
        // Valid own process succeeds
        assert_eq!(
            tm.prepare_stop(&json!(600), "221").await.unwrap_err(),
            "进程已变化，请重新确认"
        );
        let preview = tm.prepare_stop(&json!(600), "222").await.unwrap();
        let token = preview["token"].as_str().unwrap().to_owned();
        // Invalid mode consumes token and fails without issuing any remote command
        let res = tm.stop_process(&token, "invalid").await;
        assert!(res.is_err());
        // Token cannot be reused after removal
        assert!(tm.stop_process(&token, "terminate").await.is_err());

        // Prepare again with fresh live output (replace unconsumed fixture entry)
        let mut q = exec.outputs.lock().await;
        q.clear();
        q.push_back(
            "LION_GPU_PROCESSES_V1\t1006\nPROCESS\t600\t1006\tdzj\t30\t222\nEND\n".to_owned(),
        );
        q.push_back("LION_GPU_SIGNAL_SENT\n".to_owned());
        drop(q);
        let preview2 = tm.prepare_stop(&json!(600), "222").await.unwrap();
        let token2 = preview2["token"].as_str().unwrap();
        let ok = tm.stop_process(token2, "terminate").await.unwrap();
        assert_eq!(ok["signalled"], true);
        assert!(tm.stop_process(token2, "kill").await.is_err());
    }

    #[test]
    fn static_probe_strips_vlan_peer_and_filters_virtual_container_ifaces() {
        let fixture = r#"LION_TASK_STATIC_V1
===HEADER===
uid	1006
user	dzj
clk	100
page	4096
py3	1
ss	1
hidepid	0
logical	2
===LSCPU===
===CPUINFO===
===CPU_FREQ===
===DISKS===
===MOUNTS===
===NET===
IFACE	lo	unknown		772	0
IFACE	vethabc123	up	10000	1	0
IFACE	docker0	up	10000	1	0
IFACE	br-999	up	10000	1	0
IFACE	eth0.100	up	1000	1	0
ADDR	eth0.100@eth0	inet	10.0.0.5/24
ADDR	vethabc123@if9	inet	172.17.0.2/16
===PASSWD===
===END===
"#;
        let host = parse_static_probe(fixture).unwrap();
        assert_eq!(host.networks.len(), 1);
        assert_eq!(host.networks[0].name, "eth0.100");
        assert_eq!(host.networks[0].ipv4, vec!["10.0.0.5"]);
    }

    #[test]
    fn neutralize_process_error_removes_gpu_specific_labels() {
        assert_eq!(
            neutralize_process_error("只能结束自己的 GPU 进程".into()),
            "无法关闭其他用户的进程"
        );
        assert_eq!(
            neutralize_process_error("无法读取 GPU 进程归属".into()),
            "无法读取进程归属"
        );
        assert_eq!(
            neutralize_process_error("GPU 进程信息不完整".into()),
            "进程信息不完整"
        );
        assert_eq!(
            neutralize_process_error("GPU 进程编号无效".into()),
            "进程编号无效"
        );
    }

    #[tokio::test]
    async fn unavailable_ss_reports_null_net_rate_for_own_processes() {
        let sample_no_ss = sample_fixture(1000, 100, 300, 10, 0, 0, 0, 0, 0, 0, 0)
            .replace("python3\t1", "python3\t0");
        let exec = Arc::new(FakeExec {
            outputs: AsyncMutex::new(VecDeque::from([
                FIXTURE_STATIC.to_owned(),
                sample_no_ss,
            ])),
            commands: AsyncMutex::new(Vec::new()),
        });
        let tm = TaskManager::new(exec);
        let snap = tm.sample().await.unwrap();
        assert_eq!(snap["perProcessNetAvailable"], false);
        let own = snap["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pid"] == 600)
            .unwrap();
        assert!(own["netBytesPerSec"].is_null());
    }

    #[tokio::test]
    async fn mount_usage_aggregates_per_disk_dedups_dev_and_handles_unmounted() {
        let static_info = r#"LION_TASK_STATIC_V1
===HEADER===
uid	1006
user	dzj
clk	100
page	4096
py3	1
ss	0
hidepid	0
logical	2
===LSCPU===
===CPUINFO===
===CPU_FREQ===
===DISKS===
NAME="nvme1n1" TYPE="disk" SIZE="10000" ROTA="0" TRAN="nvme" MODEL="SYS"
NAME="sda" TYPE="disk" SIZE="20000" ROTA="1" TRAN="sata" MODEL="DATA"
NAME="sdb" TYPE="disk" SIZE="30000" ROTA="1" TRAN="sata" MODEL="EMPTY"
===MOUNTS===
nvme1n1p1 nvme1n1 /
nvme1n1p2 nvme1n1 /bind
sda  /data1
===NET===
===PASSWD===
===END===
"#;
        let dynamic = r#"LION_TASK_SAMPLE_V1
===TIME===
1000
===MODE===
python3	0
===CPU===
cpu  100 0 0 300 0 0 0 0
===SYS===
uptime	100
loadavg	0.1 0.1 0.1 1/10 100
filenr	10	0	9999
freq_mhz	2000
===MEM===
MemTotal	1024
MemAvailable	512
===DISK===
===NET===
===MOUNT_USAGE===
/	dev-root	1000	250	700
/bind	dev-root	1000	250	700
/data1	dev-data	2000	1500	400
===PROTECTED===
===PROC===
===SOCK===
===END===
"#;
        let exec = Arc::new(FakeExec {
            outputs: AsyncMutex::new(VecDeque::from([
                static_info.to_owned(),
                dynamic.to_owned(),
            ])),
            commands: AsyncMutex::new(Vec::new()),
        });
        let tm = TaskManager::new(exec);
        let snap = tm.sample().await.unwrap();
        let disks = snap["performance"]["disks"].as_array().unwrap();
        let nvme = disks.iter().find(|d| d["name"] == "nvme1n1").unwrap();
        let sda = disks.iter().find(|d| d["name"] == "sda").unwrap();
        let sdb = disks.iter().find(|d| d["name"] == "sdb").unwrap();
        // Bind mount sharing dev-root MUST NOT be double-counted or duplicated
        assert_eq!(nvme["fsTotalBytes"], 1000);
        assert_eq!(nvme["usedBytes"], 250);
        assert_eq!(nvme["availableBytes"], 700);
        assert_eq!(nvme["usagePercent"], 25.0);
        assert_eq!(nvme["mountUsages"].as_array().unwrap().len(), 1);
        assert_eq!(nvme["mountUsages"][0]["path"], "/");
        assert_eq!(sda["fsTotalBytes"], 2000);
        assert_eq!(sda["usedBytes"], 1500);
        assert_eq!(sda["usagePercent"], 75.0);
        // Unmounted disk reports null usage fields
        assert!(sdb["fsTotalBytes"].is_null());
        assert!(sdb["usedBytes"].is_null());
        assert!(sdb["usagePercent"].is_null());
        assert_eq!(sdb["mountUsages"].as_array().unwrap().len(), 0);
        assert_eq!(unescape_hex_escapes("/mnt/my\\x20disk"), "/mnt/my disk");
    }
}
