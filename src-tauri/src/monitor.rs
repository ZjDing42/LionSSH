//! Per-connection monitoring and narrowly scoped remote operations.
//!
//! Renderer input can select an operation, a validated job ID, or a one-use
//! confirmation token. It can never supply a remote command or shell fragment.
mod resident;
use crate::gpu_process::{self, StopTicket};
use crate::ssh::Executor;
use base64::{engine::general_purpose::STANDARD, Engine};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, Notify, OnceCell};
use tokio_util::sync::CancellationToken;

const GPU_QUERY: &str = "nvidia-smi --query-gpu=index,uuid,name,memory.total,memory.used,utilization.gpu --format=csv,noheader,nounits";
const COMPUTE_QUERY: &str = "nvidia-smi --query-compute-apps=gpu_uuid,pid,process_name,used_memory --format=csv,noheader,nounits";
const SUMMARY_QUERY: &str = "nvidia-smi";
const GPU_MODELS_QUERY: &str = r#"for file in /proc/driver/nvidia/gpus/*/information; do
    [ -r "$file" ] || continue
    bus=${file%/information}
    bus=${bus##*/}
    model=$(sed -n 's/^Model:[[:space:]]*//p' "$file" 2>/dev/null) || continue
    printf '%s\t%s\n' "$bus" "$model"
done
:"#;
const MAX_OUTPUT: usize = 4_194_304;
const JOB_LOG_LIMIT: usize = 1_048_576;
const SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const TOKEN_LIFETIME: u64 = 60_000;
const SLURM_INTERVAL_SEC: u64 = 30;
const JOB_PROBE_DEADLINE_SEC: u64 = 45;
const JOB_BATCH_CONCURRENCY: usize = 6;
const JOB_BATCH_PER_JOB_TIMEOUT_SEC: u64 = 15;
type Events = Arc<dyn Fn(&str, Value) + Send + Sync>;

fn slurm_query_timeout(interval_sec: u64) -> Duration {
    Duration::from_secs(interval_sec.saturating_sub(5).max(5))
}

fn command_timeout(command: &str, storage: bool) -> Duration {
    if storage {
        Duration::from_secs(120)
    } else if command.starts_with("squeue ")
        || command == "squeue"
        || command.starts_with("srun ")
    {
        slurm_query_timeout(SLURM_INTERVAL_SEC)
    } else {
        Duration::from_secs(8)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn re(pattern: &str) -> Regex {
    // A large Slurm queue can contain tens of thousands of rows. Compile each
    // fixed parser expression once; Regex clones share the compiled program.
    static EXPRESSIONS: std::sync::OnceLock<std::sync::RwLock<HashMap<String, Regex>>> =
        std::sync::OnceLock::new();
    let expressions = EXPRESSIONS.get_or_init(|| std::sync::RwLock::new(HashMap::new()));
    if let Some(expression) = expressions
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(pattern)
    {
        return expression.clone();
    }
    let expression = Regex::new(pattern).expect("constant regular expression");
    expressions
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pattern.to_owned(), expression.clone());
    expression
}
fn text(value: &Value, field: &str) -> String {
    value[field].as_str().unwrap_or("").to_owned()
}
fn limited(value: &str) -> String {
    value.chars().take(500).collect()
}
fn merge(target: &mut Value, source: Value) {
    if let (Some(t), Some(s)) = (target.as_object_mut(), source.as_object()) {
        t.extend(s.clone());
    }
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn normalize_gpu(options: &Value) -> Value {
    let number = |key: &str, default: f64, min: f64, max: f64| {
        options[key]
            .as_f64()
            .filter(|n| n.is_finite())
            .unwrap_or(default)
            .clamp(min, max)
    };
    json!({"scope":match options["scope"].as_str(){Some(v @ ("all"|"mine"))=>v,_=>"auto"},"enabled": options["enabled"] != false, "intervalSec": number("intervalSec",5.,2.,300.).round() as u64,
        "idleUtil":number("idleUtil",5.,0.,100.), "idleMemoryMiB":number("idleMemoryMiB",512.,0.,1_000_000.),
        "stableSamples":number("stableSamples",2.,1.,10.).round() as u64})
}

fn strip_ansi(input: &str) -> String {
    re(r"\x1b\[[0-9;]*m").replace_all(input, "").into_owned()
}
fn gpu_availability(error: &QueryError) -> &'static str {
    let output = strip_ansi(&error.output);
    if re(r"(?i)failed to initialize NVML|couldn['’]?t communicate with the NVIDIA driver|driver(?:/library)? version mismatch|insufficient permissions?|permission denied|access (?:is )?denied|timed? out|timeout|查询超时").is_match(&output){return if error.detected{"available"}else{"unknown"};}
    if re(r"(?i)\bNo devices were found\b|\bNo NVIDIA GPUs? (?:were |was )?found\b")
        .is_match(&output)
    {
        return "absent";
    }
    if re(r#"(?i)(?:nvidia-smi(?:\.exe)?(?:['"’])?\s*:?\s*(?:command )?not found|(?:command )?not found\s*:?\s*nvidia-smi|nvidia-smi[^\r\n]*is not recognized|无法找到[^\r\n]*nvidia-smi|nvidia-smi[^\r\n]*不是内部或外部命令)"#).is_match(&output){return "unavailable";}
    if error.detected {
        "available"
    } else {
        "unknown"
    }
}
fn gpu_reason(error: &QueryError, availability: &str) -> String {
    match availability {
        "absent" => "未检测到 NVIDIA 显卡".into(),
        "unavailable" => "未安装或无法找到 nvidia-smi，无法判断是否存在 NVIDIA 显卡".into(),
        _ => limited(&error.message),
    }
}
fn parse_csv(input: &str) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = input.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if quoted && chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = !quoted;
                }
            }
            ',' if !quoted => {
                row.push(field.trim().to_owned());
                field.clear();
            }
            '\r' | '\n' if !quoted => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(field.trim().to_owned());
                field.clear();
                if row.iter().any(|v| !v.is_empty()) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
            }
            _ => field.push(c),
        }
    }
    if quoted {
        return Err("nvidia-smi 返回了不完整的 CSV 数据".into());
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field.trim().to_owned());
        if row.iter().any(|v| !v.is_empty()) {
            rows.push(row);
        }
    }
    Ok(rows)
}
fn measurement(value: &str) -> Value {
    if value.is_empty() || re(r"(?i)N/A|Not Supported|Unknown").is_match(value) {
        return Value::Null;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.)
        .map(|v| json!(v))
        .unwrap_or(Value::Null)
}
fn parse_gpu_rows(input: &str) -> Result<Vec<Value>, String> {
    let mut cards = Vec::new();
    for row in parse_csv(input)? {
        if row.len() != 6 || !re(r"^\d+$").is_match(&row[0]) || !row[1].starts_with("GPU-") {
            return Err("无法解析 nvidia-smi 显卡数据".into());
        }
        let index = row[0]
            .parse::<u32>()
            .map_err(|_| "无法解析 nvidia-smi 显卡编号")?;
        cards.push(json!({"index":index,"uuid":row[1],"name":row[2],"memoryTotalMiB":measurement(&row[3]),"memoryUsedMiB":measurement(&row[4]),"utilization":measurement(&row[5])}));
    }
    if cards.is_empty() {
        return Err("未检测到 NVIDIA 显卡".into());
    }
    cards.sort_by_key(|v| v["index"].as_u64());
    Ok(cards)
}
fn parse_compute_rows(input: &str) -> Result<Vec<Value>, String> {
    if input.trim().is_empty() || re(r"(?i)^No running processes found\.?$").is_match(input.trim())
    {
        return Ok(Vec::new());
    }
    parse_csv(input)?
        .into_iter()
        .map(|row| {
            if row.len() != 4
                || !re(r"^(GPU-|MIG-)").is_match(&row[0])
                || !re(r"^\d+$").is_match(&row[1])
            {
                return Err("无法解析 nvidia-smi 计算进程数据".into());
            }
            let pid = row[1]
                .parse::<u64>()
                .map_err(|_| "无法解析 nvidia-smi 计算进程编号")?;
            Ok(json!({"uuid":row[0],"pid":pid,"name":row[2],"memoryUsedMiB":measurement(&row[3])}))
        })
        .collect()
}
fn gpu_pci_bus_id(value: &str) -> Option<String> {
    let pattern = re(r"(?i)^([0-9a-f]{4,8}):([0-9a-f]{2}:[0-9a-f]{2}\.[0-7])$");
    let parts = pattern.captures(value)?;
    let domain = u32::from_str_radix(&parts[1], 16).ok()?;
    Some(format!("{domain:08x}:{}", parts[2].to_ascii_lowercase()))
}

fn parse_gpu_models(output: &str) -> HashMap<String, String> {
    output
        .lines()
        .filter_map(|line| {
            let (bus, name) = line.split_once('\t')?;
            let name = name.trim();
            if name.is_empty() || name.chars().any(char::is_control) {
                return None;
            }
            Some((gpu_pci_bus_id(bus)?, name.to_owned()))
        })
        .collect()
}

fn parse_summary(input: &str) -> Result<(Vec<Value>, Vec<Value>, bool), String> {
    let input = strip_ansi(input);
    if !re(r"(?i)NVIDIA-SMI").is_match(&input) {
        return Err("无法识别 nvidia-smi 状态表".into());
    }
    let lines = input.lines().collect::<Vec<_>>();
    let process_index = lines
        .iter()
        .position(|v| re(r"(?i)^\s*\|\s*Processes\s*:").is_match(v));
    let mut rows: Vec<Value> = Vec::new();
    let mut measured = Vec::new();
    let heading = re(r"(?i)^(\d+)\s+(.+?)\s+(?:On|Off|N/A)$");
    let memory = re(r"(?i)^(\d+(?:\.\d+)?|N/A)\s*(?:MiB)?\s*/\s*(\d+(?:\.\d+)?|N/A)\s*(?:MiB)?$");
    for line in &lines[..process_index.unwrap_or(lines.len())] {
        if !line.trim_start().starts_with('|') {
            continue;
        }
        let cells = line.split('|').skip(1).collect::<Vec<_>>();
        if cells.len() < 4 {
            continue;
        }
        let cells = cells[..cells.len() - 1]
            .iter()
            .map(|v| v.trim())
            .collect::<Vec<_>>();
        if let Some(h) = heading.captures(cells[0]) {
            if measured.last() == Some(&false) {
                return Err("nvidia-smi 显卡状态表不完整".into());
            }
            let index = h[1]
                .parse::<u32>()
                .map_err(|_| "无法解析 nvidia-smi 显卡编号")?;
            let name = h[2].trim();
            let mut row = json!({"index":index,"uuid":format!("GPU-summary-{index}"),"name":name,"memoryTotalMiB":null,"memoryUsedMiB":null,"utilization":null});
            if name.ends_with("...") || name.ends_with('…') {
                if let Some(bus) = cells[1].split_whitespace().next().and_then(gpu_pci_bus_id) {
                    row["pciBusId"] = json!(bus);
                }
            }
            rows.push(row);
            measured.push(false);
            continue;
        }
        if re(r"^\d+\s+").is_match(cells[0]) {
            return Err("无法解析 nvidia-smi 显卡名称行".into());
        }
        if rows.is_empty() || measured.last() == Some(&true) {
            continue;
        }
        if let Some(m) = memory.captures(cells[1]) {
            let row = rows.last_mut().unwrap();
            row["memoryUsedMiB"] = measurement(&m[1]);
            row["memoryTotalMiB"] = measurement(&m[2]);
            row["utilization"] = re(r"^(\d+(?:\.\d+)?)%\s")
                .captures(cells[2])
                .map(|u| measurement(&u[1]))
                .unwrap_or(Value::Null);
            *measured.last_mut().unwrap() = true;
        }
    }
    let indices = rows
        .iter()
        .map(|v| v["index"].as_u64().unwrap())
        .collect::<HashSet<_>>();
    if rows.is_empty() || measured.contains(&false) || indices.len() != rows.len() {
        return Err("nvidia-smi 显卡状态表不完整".into());
    }
    let mut processes = Vec::new();
    let mut complete = false;
    if let Some(index) = process_index {
        let mut started = false;
        let mut closed = false;
        let mut recognized = 0;
        let mut empty = false;
        let mut invalid = false;
        let mut header = false;
        let process = re(
            r"(?i)^(\d+)\s+(?:(?:N/A|\d+)\s+(?:N/A|\d+)\s+)?(\d+)\s+(C\+G|C|M|G)\s+(.+?)\s+(\d+(?:\.\d+)?|N/A)\s*(?:MiB)?$",
        );
        for line in &lines[index + 1..] {
            if re(r"(?i)GPU\s+(?:GI\s+CI\s+)?PID\s+Type\s+Process name").is_match(line) {
                header = true;
            }
            if re(r"^\s*\|=+\|\s*$").is_match(line) {
                started = true;
                continue;
            }
            if !started {
                continue;
            }
            if re(r"^\s*\+-+\+\s*$").is_match(line) {
                closed = true;
                break;
            }
            if !line.trim_start().starts_with('|') {
                if !line.trim().is_empty() && !line.trim().starts_with("[LION read-only snapshot") {
                    invalid = true;
                }
                continue;
            }
            let content = line
                .trim()
                .trim_start_matches('|')
                .trim_end_matches('|')
                .trim();
            if content.is_empty() {
                continue;
            }
            if re(r"(?i)^No running processes found\.?$").is_match(content) {
                empty = true;
                continue;
            }
            if let Some(p) = process.captures(content) {
                let index = p[1].parse::<u64>().unwrap_or(u64::MAX);
                if !indices.contains(&index) {
                    invalid = true;
                    continue;
                }
                recognized += 1;
                if p[4].rsplit('/').next() != Some("Xorg") {
                    processes.push(json!({"uuid":format!("GPU-summary-{}",&p[1]),"pid":p[2].parse::<u64>().map_err(|_|"进程编号无效")?,"name":&p[4],"type":p[3].to_uppercase(),"memoryUsedMiB":measurement(&p[5])}));
                }
            } else {
                invalid = true;
            }
        }
        complete = header && closed && !invalid && (recognized > 0 || empty);
    }
    for row in &mut rows {
        row["processesKnown"] = json!(complete);
    }
    Ok((rows, processes, complete))
}
fn summarize_gpu(
    rows: &[Value],
    processes: &[Value],
    options: &Value,
    previous: &[Value],
) -> Value {
    let settings = normalize_gpu(options);
    let known = rows
        .iter()
        .map(|v| v["uuid"].as_str().unwrap_or(""))
        .collect::<HashSet<_>>();
    let unknown_processes = processes
        .iter()
        .any(|v| !known.contains(v["uuid"].as_str().unwrap_or("")));
    let cards=rows.iter().map(|card|{
        let all=processes.iter().filter(|p|p["uuid"]==card["uuid"]).cloned().collect::<Vec<_>>();
        let own=all.iter().filter(|p|p["type"]!="G").cloned().collect::<Vec<_>>();
        let candidate=!unknown_processes && card["processesKnown"]!=false && own.is_empty()
            && card["utilization"].as_f64().is_some_and(|v|v<=settings["idleUtil"].as_f64().unwrap())
            && card["memoryUsedMiB"].as_f64().is_some_and(|v|v<=settings["idleMemoryMiB"].as_f64().unwrap());
        let stable=if candidate{previous.iter().find(|v|v["uuid"]==card["uuid"]).and_then(|v|v["stableCount"].as_u64()).unwrap_or(0).saturating_add(1).min(settings["stableSamples"].as_u64().unwrap())}else{0};
        let mut result=card.clone();merge(&mut result,json!({"processes":all,"computeProcesses":own,"idle":stable>=settings["stableSamples"].as_u64().unwrap(),"idleCandidate":candidate,"stableCount":stable}));result
    }).collect::<Vec<_>>();
    let idle_count = cards.iter().filter(|v| v["idle"] == true).count();
    json!({"cards":cards,"idleCount":idle_count,"total":rows.len()})
}

// Put the unbounded job name last so spaces and delimiters in the name survive.
const SQUEUE_COMMAND: &str = "squeue -o '%Q|%i|%P|%u|%t|%M|%D|%R|%j'";
const SQUEUE_HEADER: &str = "PRIORITY|JOBID|PARTITION|USER|ST|TIME|NODES|NODELIST(REASON)|NAME";
const SQUEUE_GPU_COMMAND: &str = "squeue --local --json -t RUNNING,COMPLETING,SUSPENDED,CONFIGURING";

fn slurm_queue_command(command: &str, username: &str, scope: &str) -> Result<String, String> {
    if scope == "all" {
        return Ok(command.into());
    }
    if scope != "mine" {
        return Err("作业查询范围不正确".into());
    }
    if username.is_empty()
        || username.chars().count() > 128
        || username.chars().any(|v| v.is_control())
    {
        return Err("作业查询用户名不正确".into());
    }
    let value = if re(r"^[A-Za-z0-9_][A-Za-z0-9_.@-]*\$?$").is_match(username) {
        username.into()
    } else {
        quote(username)
    };
    Ok(format!("{command} -u {value}"))
}
fn squeue_command(username: &str, scope: &str) -> Result<String, String> {
    slurm_queue_command(SQUEUE_COMMAND, username, scope)
}

fn slurm_json_number(value: &Value) -> Option<u64> {
    if value["set"] == true && value["infinite"] != true {
        value["number"].as_u64()
    } else {
        value.as_u64()
    }
}

fn slurm_gpu_job_id(record: &Value) -> Option<String> {
    if let Some(array) = slurm_json_number(&record["array_job_id"]).filter(|id| *id > 0) {
        return Some(format!(
            "{array}_{}",
            slurm_json_number(&record["array_task_id"])?
        ));
    }
    if let Some(heterogeneous) = slurm_json_number(&record["het_job_id"]).filter(|id| *id > 0) {
        return Some(format!(
            "{heterogeneous}+{}",
            slurm_json_number(&record["het_job_offset"])?
        ));
    }
    Some(slurm_json_number(&record["job_id"])?.to_string())
}

// Each successful primary sample invalidates GRES from the previous request,
// even when all base rows are identical and only metadata crosses IPC.
pub(crate) fn clear_slurm_gpu_indices(state: &mut Value) {
    for row in state["jobs"].as_array_mut().into_iter().flatten() {
        if let Some(fields) = row.as_object_mut() {
            fields.remove("gpuIndices");
        }
    }
}

fn apply_slurm_gpu_indices(data: &Value, jobs: &mut [Value]) -> Vec<Value> {
    let mut updates = Vec::new();
    let Some(records) = data["jobs"].as_array() else {
        return updates;
    };
    let gres = re(r"(?:^|,)\s*(?:gres/)?gpu:[^,()]*\(IDX:([0-9,-]+)\)");
    let allocations: HashMap<_, _> = records
        .iter()
        .filter_map(|record| {
            let id = slurm_gpu_job_id(record)?;
            let user = record["user_name"].as_str()?;
            let mut indices = BTreeSet::new();
            for detail in record["gres_detail"].as_array()?.iter().filter_map(Value::as_str) {
                for entry in gres.captures_iter(detail) {
                    for item in entry[1].split(',') {
                        let (first, last) = item.split_once('-').unwrap_or((item, item));
                        if let (Ok(first), Ok(last)) = (first.parse::<u32>(), last.parse::<u32>()) {
                            // A real GPU inventory is small. Bound ranges before expanding them.
                            if last < 4096 {
                                indices.extend(first..=last);
                            }
                        }
                    }
                }
            }
            Some(((id, user), (record["cluster"].as_str(), indices)))
        })
        .collect();
    for (index, row) in jobs.iter_mut().enumerate().filter(|(_, row)| has_slurm_allocation(row)) {
        let (Some(id), Some(user)) = (row["id"].as_str(), row["user"].as_str()) else {
            continue;
        };
        if let Some((cluster, indices)) = allocations.get(&(id.to_owned(), user)) {
            let same_cluster = row["cluster"].as_str().is_none_or(|name| Some(name) == *cluster);
            if same_cluster && !indices.is_empty() {
                row["gpuIndices"] = json!(indices);
                updates.push(json!({"index":index,"id":row["id"],"user":row["user"],
                    "cluster":row["cluster"],"gpuIndices":row["gpuIndices"]}));
            }
        }
    }
    updates
}

fn has_slurm_allocation(row: &Value) -> bool {
    matches!(
        row["stateCode"].as_str(),
        Some("R" | "RUNNING" | "CG" | "COMPLETING" | "S" | "SUSPENDED" | "CF" | "CONFIGURING")
    )
}
fn translate_state(code: &str) -> (&'static str, &'static str) {
    let code = code.to_uppercase();
    let code = code.trim_end_matches('+');
    match code {
        "BF" | "BOOT_FAIL" => ("节点启动失败", "negative"),
        "CA" | "CANCELLED" => ("已取消", "neutral"),
        "CD" | "COMPLETED" => ("已完成", "positive"),
        "CF" | "CONFIGURING" => ("准备资源", "pending"),
        "CG" | "COMPLETING" => ("正在收尾", "pending"),
        "DL" | "DEADLINE" => ("超过截止期限", "negative"),
        "F" | "FAILED" => ("执行失败", "negative"),
        "NF" | "NODE_FAIL" => ("节点故障", "negative"),
        "OOM" | "OUT_OF_MEMORY" => ("内存不足", "negative"),
        "PD" | "PENDING" => ("排队等待", "pending"),
        "PR" | "PREEMPTED" => ("已被抢占", "negative"),
        "R" | "RUNNING" => ("运行中", "positive"),
        "RD" | "RESV_DEL_HOLD" => ("预约删除后挂起", "pending"),
        "RF" | "REQUEUE_FED" => ("联邦重新排队", "pending"),
        "RH" | "REQUEUE_HOLD" => ("重新排队并挂起", "pending"),
        "RQ" | "REQUEUED" => ("重新排队", "pending"),
        "RS" | "RESIZING" => ("调整资源规模", "pending"),
        "RV" | "REVOKED" => ("联邦作业已撤回", "neutral"),
        "SI" | "SIGNALING" => ("正在发送信号", "pending"),
        "SE" | "SPECIAL_EXIT" => ("特殊退出后挂起", "pending"),
        "SO" | "STAGE_OUT" => ("正在迁出数据", "pending"),
        "ST" | "STOPPED" => ("已停止（保留资源）", "neutral"),
        "S" | "SUSPENDED" => ("已暂停", "neutral"),
        "TO" | "TIMEOUT" => ("运行超时", "negative"),
        "EXPEDITING" => ("加急调度", "pending"),
        "LAUNCH_FAILED" => ("启动失败", "negative"),
        "POWER_UP_NODE" => ("等待节点启动", "pending"),
        "RECONFIG_FAIL" => ("节点配置失败", "negative"),
        "UPDATE_DB" => ("正在更新作业数据库", "pending"),
        _ => ("未知状态", "neutral"),
    }
}
fn reason_label(code: &str) -> Option<&'static str> {
    Some(match code.to_ascii_lowercase().as_str() {
        "accountingpolicy" => "受计费策略限制",
        "accountnotallowed" => "账户无权使用该分区",
        "associationjoblimit" => "关联配额的作业数已达上限",
        "associationresourcelimit" => "关联配额的资源已达上限",
        "associationtimelimit" => "关联配额的时长已达上限",
        "assocmaxjobslimit" => "关联配额的单用户运行作业数已达上限",
        "assocmaxsubmitjoblimit" => "关联配额的单用户提交作业数已达上限",
        "badconstraints" => "作业资源条件无法满足",
        "begintime" => "尚未到最早启动时间",
        "burstbufferoperation" => "突发缓存操作失败",
        "burstbufferresources" => "突发缓存资源不足",
        "burstbufferstagein" => "正在准备突发缓存数据",
        "cleaning" => "正在清理上次运行",
        "constraints" => "当前无法满足资源条件",
        "deadline" => "无法按截止期限完成",
        "dependency" => "等待依赖作业满足条件",
        "dependencyneversatisfied" => "依赖条件无法满足",
        "fedjoblock" => "等待联邦集群同步锁",
        "inactivelimit" => "超过作业无活动时长限制",
        "invalidaccount" => "作业账户无效",
        "invalidqos" => "服务质量配置无效",
        "jobarraytasklimit" => "作业数组并发任务数已达上限",
        "jobheldadmin" => "管理员挂起作业",
        "jobhelduser" => "用户或账户协调员挂起作业",
        "jobholdmaxrequeue" => "重新排队次数已达上限",
        "joblaunchfailure" => "作业启动失败",
        "licenses" => "等待许可证",
        "maxmemperlimit" => "超过单处理器或单节点内存上限",
        "nodedown" => "所需节点已停机",
        "nonzeroexitcode" => "作业以非零状态退出",
        "none" => "等待本轮调度评估",
        "outofmemory" => "作业内存不足",
        "partitionconfig" => "违反分区配置限制",
        "partitiondown" => "分区已停机",
        "partitioninactive" => "分区未启用",
        "partitionnodelimit" => "不满足分区节点数限制或所需节点不可用",
        "partitiontimelimit" => "超过分区运行时长上限",
        "priority" => "等待更高优先级作业",
        "prolog" => "正在运行作业启动前脚本",
        "qosjoblimit" => "服务质量配额的作业数已达上限",
        "qosresourcelimit" => "服务质量配额的资源已达上限",
        "qostimelimit" => "服务质量配额的时长已达上限",
        "qosusagethreshold" => "未满足服务质量使用量阈值",
        "qosnotallowed" => "无权使用所选服务质量配置",
        "reqnodenotavail" => "指定节点当前不可用",
        "reservation" => "等待预约资源",
        "reservationdeleted" => "所选预约已被删除",
        "resources" => "等待可用资源",
        "scheddefer" => "调度器延后即时资源分配",
        "systemfailure" => "调度系统或基础设施故障",
        "timelimit" => "已用尽运行时长",
        "waitingforscheduling" => "等待调度器确定原因",
        _ => return None,
    })
}
fn resource_name(code: &str) -> Option<&'static str> {
    Some(match code.to_ascii_lowercase().as_str() {
        "bb" => "突发缓存",
        "billing" => "计费资源",
        "cpu" => "处理器",
        "energy" => "能耗",
        "gres" => "通用资源",
        "jobs" | "job" => "运行作业数",
        "license" | "licenses" => "许可证",
        "mem" | "memory" => "内存",
        "node" | "nodes" => "节点数",
        "submitjobs" | "submitjob" => "提交作业数",
        "unknown" => "未识别资源",
        "wall" | "wallduration" => "运行时长",
        _ => return None,
    })
}
fn family_reason(code: &str) -> Option<String> {
    if let Some(c) = re(r"(?i)^(Assoc|QOS)(Grp|Max|Min)(.+)$").captures(code) {
        let owner = if c[1].eq_ignore_ascii_case("Assoc") {
            "关联配额"
        } else {
            "服务质量配额"
        };
        let kind = c[2].to_ascii_lowercase();
        let mut suffix = re(r"(?i)(?:Limit|NotSatisfied)$")
            .replace(&c[3], "")
            .into_owned();
        let mut scope = "";
        if let Some(p) = re(r"(?i)Per(Job|Node|User)$").captures(&suffix) {
            scope = match p[1].to_ascii_lowercase().as_str() {
                "job" => "单作业",
                "node" => "单节点",
                _ => "单用户",
            };
            suffix.truncate(p.get(0).unwrap().start());
        }
        let mut duration = "";
        if re(r"(?i)RunMinutes$").is_match(&suffix) {
            duration = "运行中作业累计时长";
            suffix = re(r"(?i)RunMinutes$").replace(&suffix, "").into_owned();
        } else if re(r"(?i)Minutes$").is_match(&suffix) {
            duration = "累计使用时长";
            suffix = re(r"(?i)Minutes$").replace(&suffix, "").into_owned();
        }
        let resource = resource_name(&suffix)?;
        return Some(match kind.as_str() {
            "grp" => format!(
                "{owner}的{resource}{}已达上限",
                if duration.is_empty() {
                    "总量"
                } else {
                    duration
                }
            ),
            "min" => format!("{resource}请求未达到{owner}下限"),
            _ => format!(
                "{owner}的{scope}{resource}{}超过上限",
                if duration.is_empty() {
                    "请求"
                } else {
                    duration
                }
            ),
        });
    }
    let regex = re(r"(?i)^Max(.+)PerAccount$");
    let c = regex.captures(code)?;
    Some(format!(
        "超过服务质量配额的单账户{}上限",
        resource_name(&c[1])?
    ))
}
fn full_reason_label(phrase: &str) -> Option<&'static str> {
    let normalized = phrase
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    Some(match normalized.as_str() {
        "nodes required for job are down, drained or reserved for jobs in higher priority partitions" => {
            "所需节点已停机、排空或已被高优先级分区预留"
        }
        "job violates accounting/qos policy (job submit limit, user's size and/or time limits)" => {
            "违反账户或服务质量策略（提交数、规模或时长受限）"
        }
        "reservation for job is invalid" | "requested reservation is invalid" => {
            "作业请求的预约无效"
        }
        "job held by admin" => "管理员挂起作业",
        "job held by user" => "用户或账户协调员挂起作业",
        "dependency never satisfied" => "依赖条件无法满足",
        "bad constraints" => "作业资源条件无法满足",
        "begin time" => "尚未到最早启动时间",
        "waiting for scheduling" => "等待调度器确定原因",
        "partition down" => "分区已停机",
        "partition inactive" => "分区未启用",
        "partition time limit" => "超过分区运行时长上限",
        "partition node limit" => "不满足分区节点数限制或所需节点不可用",
        "partition config" => "违反分区配置限制",
        "out of memory" => "作业内存不足",
        "time limit" => "已用尽运行时长",
        "non zero exit code" => "作业以非零状态退出",
        "node fail" => "所需节点已停机",
        "boot fail" => "节点启动失败",
        "system failure" => "调度系统或基础设施故障",
        "job launch failure" => "作业启动失败",
        _ => return None,
    })
}

fn translate_reason(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(label) = full_reason_label(trimmed) {
        return label.to_owned();
    }
    // Replace known comma-containing official Slurm sentences before splitting on ','.
    let mut prepared = trimmed.to_owned();
    const KNOWN_COMMA_PHRASES: &[(&str, &str)] = &[
        (
            r"(?i)Nodes[_ ]required[_ ]for[_ ]job[_ ]are[_ ]DOWN,[_ ]DRAINED[_ ]or[_ ]reserved[_ ]for[_ ]jobs[_ ]in[_ ]higher[_ ]priority[_ ]partitions",
            "__LION_REASON_NODES_DOWN_DRAINED_RESERVED__",
        ),
        (
            r"(?i)Job[_ ]violates[_ ]accounting/QOS[_ ]policy[_ ]\(job[_ ]submit[_ ]limit,[_ ]user's[_ ]size[_ ]and/or[_ ]time[_ ]limits\)",
            "__LION_REASON_POLICY_LIMIT__",
        ),
    ];
    for (pat, sentinel) in KNOWN_COMMA_PHRASES {
        prepared = re(pat).replace_all(&prepared, *sentinel).into_owned();
    }

    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0u32;
    for (index, c) in prepared.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(prepared[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(prepared[start..].trim());

    let mut translated = Vec::new();
    for part in parts.into_iter().filter(|v| !v.is_empty()) {
        let item = match part {
            "__LION_REASON_NODES_DOWN_DRAINED_RESERVED__" => {
                "所需节点已停机、排空或已被高优先级分区预留".to_owned()
            }
            "__LION_REASON_POLICY_LIMIT__" => {
                "违反账户或服务质量策略（提交数、规模或时长受限）".to_owned()
            }
            _ => {
                if let Some(label) = full_reason_label(part) {
                    label.to_owned()
                } else if let Some(c) = re(r"(?i)^UnavailableNodes\s*:\s*(.*)$").captures(part) {
                    format!("不可用节点：{}", &c[1])
                } else {
                    let (code, detail) = part
                        .split_once(':')
                        .map(|(c, d)| (c.trim(), Some(d.trim())))
                        .unwrap_or((part.trim(), None));
                    let label = reason_label(code)
                        .map(str::to_string)
                        .or_else(|| family_reason(code));
                    match label {
                        Some(label) => format!(
                            "{label}{}",
                            detail.map(|d| format!("：{d}")).unwrap_or_default()
                        ),
                        None => "未知原因".into(),
                    }
                }
            }
        };
        // Collapse consecutive "未知原因" entries so an unknown comma-separated sentence never repeats.
        if item == "未知原因" && translated.last().is_some_and(|prev: &String| prev == "未知原因") {
            continue;
        }
        translated.push(item);
    }
    translated.join("；")
}
fn valid_fields(fields: &[String]) -> bool {
    fields.len() == 8
        && re(r"^\d[\w.\[\],:%+_-]*$").is_match(&fields[0])
        && !fields[1].is_empty()
        && !fields[3].is_empty()
        && re(r"^[A-Z][A-Z_+]*$").is_match(&fields[4])
        && re(r"(?i)^(?:(?:\d+-)?\d+:\d{2}(?::\d{2})?|INVALID|UNLIMITED|N/A|-)$")
            .is_match(&fields[5])
        && re(r"^(?:\d+|N/A|-)$").is_match(&fields[6])
}
fn squeue_job(fields: &[String], priority: Option<u32>, cluster: &str) -> Value {
    let mut node_list = fields[7].as_str();
    let mut reason_code = "";
    if let Some(parts) = re(r"^(.*?)\s*\((.*)\)\s*$").captures(&fields[7]) {
        node_list = parts.get(1).unwrap().as_str().trim();
        reason_code = parts.get(2).unwrap().as_str().trim();
    }
    let (label, tone) = translate_state(&fields[4]);
    let mut job = json!({"id":fields[0],"partition":fields[1],"name":fields[2],"user":fields[3],"stateCode":fields[4],"stateLabel":label,"stateTone":tone,"elapsed":fields[5],
      "nodes":fields[6].parse::<u64>().ok(),"nodeList":if node_list=="(null)"{""}else{node_list},"reasonCode":reason_code,"reasonLabel":translate_reason(reason_code),"priority":priority});
    if !cluster.is_empty() {
        job["cluster"] = json!(cluster);
    }
    job
}

fn parse_squeue(output: &str) -> Result<Vec<Value>, String> {
    if output.len() > MAX_OUTPUT {
        return Err("squeue 输出格式不正确或超过限制".into());
    }
    const HEADER: [&str; 8] = [
        "JOBID",
        "PARTITION",
        "NAME",
        "USER",
        "ST",
        "TIME",
        "NODES",
        "NODELIST(REASON)",
    ];
    let output = strip_ansi(output);
    let mut jobs = Vec::new();
    let mut columns: Option<Vec<(usize, Option<usize>)>> = None;
    let mut saw_header = false;
    let mut has_priority = false;
    let mut has_full_user = false;
    let mut delimited = false;
    let mut cluster = String::new();
    let tokens = re(r"\S+");
    let loose = re(
        r"(?i)^\s*(\S+)\s+(\S+)\s+(.+?)\s+(\S+)\s+([A-Z][A-Z_+]*)\s+((?:\d+-)?\d+:\d{2}(?::\d{2})?|INVALID|UNLIMITED|N/A|-)\s+(\d+|N/A|-)\s*(.*)$",
    );
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(c) = re(r"(?i)^\s*CLUSTER:\s*(\S+)\s*$").captures(line) {
            cluster = c[1].into();
            columns = None;
            delimited = false;
            continue;
        }
        if re(r"(?i)^\s*squeue:\s*warning\b").is_match(line) {
            continue;
        }
        if line.trim() == SQUEUE_HEADER {
            saw_header = true;
            delimited = true;
            continue;
        }
        if delimited {
            let parts = line.splitn(9, '|').map(str::trim).collect::<Vec<_>>();
            let [priority, id, partition, user, state, time, nodes, reason, name] = parts.as_slice()
            else {
                return Err("squeue 作业行格式无法识别".into());
            };
            let fields = [*id, *partition, *name, *user, *state, *time, *nodes, *reason]
                .map(str::to_owned);
            if !valid_fields(&fields) {
                return Err("squeue 作业行格式无法识别".into());
            }
            jobs.push(squeue_job(&fields, priority.parse().ok(), &cluster));
            continue;
        }
        let priority_header = line.strip_prefix("PRIORITY|");
        let (line, priority, full_user) = if let Some(header) = priority_header {
            (header.strip_prefix("USER|").unwrap_or(header), None, None)
        } else if columns.is_some() && has_priority {
            let (priority, row) = line.split_once('|').ok_or("squeue 作业行格式无法识别")?;
            let (full_user, row) = if has_full_user {
                let (user, row) = row.split_once('|').ok_or("squeue 作业行格式无法识别")?;
                (Some(user.trim()), row)
            } else {
                (None, row)
            };
            (row, priority.trim().parse::<u32>().ok(), full_user)
        } else {
            (line, None, None)
        };
        let fields = tokens.find_iter(line).collect::<Vec<_>>();
        if fields.len() == 8 && fields.iter().zip(HEADER).all(|(a, b)| a.as_str() == b) {
            has_priority = priority_header.is_some();
            has_full_user = priority_header.is_some_and(|header| header.starts_with("USER|"));
            columns = Some(
                fields
                    .iter()
                    .enumerate()
                    .map(|(index, t)| {
                        let start = if index == 0 {
                            0
                        } else {
                            line[..fields[index - 1].end()].chars().count() + 1
                        };
                        (
                            start,
                            if index == 7 {
                                None
                            } else {
                                Some(line[..t.end()].chars().count())
                            },
                        )
                    })
                    .collect(),
            );
            saw_header = true;
            continue;
        }
        let Some(ref columns) = columns else {
            if re(r"\bJOBID\b|\bPARTITION\b").is_match(line) {
                return Err("squeue 表头无法识别，请使用默认输出格式".into());
            }
            continue;
        };
        let mut fields = columns
            .iter()
            .map(|(start, end)| {
                line.chars()
                    .skip(*start)
                    .take(end.map(|v| v.saturating_sub(*start)).unwrap_or(usize::MAX))
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        if !valid_fields(&fields) {
            fields = loose
                .captures(line)
                .map(|c| {
                    c.iter()
                        .skip(1)
                        .map(|v| v.unwrap().as_str().trim().to_owned())
                        .collect()
                })
                .ok_or("squeue 作业行格式无法识别，请使用默认输出格式")?;
            if !valid_fields(&fields) {
                return Err("squeue 作业行格式无法识别，请使用默认输出格式".into());
            }
        }
        if let Some(user) = full_user {
            fields[3] = user.to_owned();
        }
        jobs.push(squeue_job(&fields, priority, &cluster));
    }
    if !saw_header {
        return Err("squeue 未返回可识别的作业表头".into());
    }
    Ok(jobs)
}
fn slurm_availability(error: &QueryError) -> &'static str {
    if error.exit==Some(127)||re(r"(?i)(?:squeue(?::|\s).*?(?:command not found|not found|未找到|找不到)|command not found.*squeue)").is_match(&error.output){return "unavailable";}
    if re(r"(?i)squeue:|slurm_load_jobs|slurmctld|slurm\.conf|slurm_init|slurm_(?:receive|send|protocol)|permission denied|access denied|invalid user").is_match(&error.output){"available"}else{"unknown"}
}

#[derive(Debug)]
struct JobId {
    base: String,
    kind: &'static str,
    array_task: Option<String>,
    component: Option<String>,
    command_id: String,
}
impl JobId {
    fn info_command(&self) -> String {
        format!(
            "scontrol show job {}",
            literal(if self.kind == "array-group" {
                &self.base
            } else {
                &self.command_id
            })
        )
    }
}
fn literal(value: &str) -> String {
    if value.contains('[') {
        quote(value)
    } else {
        value.into()
    }
}
fn validate_job_id(value: &str) -> Result<JobId, String> {
    if value.len() > 256 {
        return Err("作业 ID 格式不正确".into());
    }
    let number = r"(?:0|[1-9][0-9]{0,9})";
    let range = format!(r"{number}(?:-{number}(?::[1-9][0-9]{{0,9}})?)?");
    let regex = re(&format!(
        r"^([1-9][0-9]{{0,9}})(?:_({number})|_\[({range}(?:,{range})*)(?:%([1-9][0-9]{{0,9}}))?\]|\+({number}))?$"
    ));
    let c = regex
        .captures(value)
        .ok_or("作业 ID 格式不正确，请刷新作业列表")?;
    let kind = if c.get(2).is_some() {
        "array"
    } else if c.get(3).is_some() {
        "array-group"
    } else if c.get(5).is_some() {
        "heterogeneous"
    } else {
        "job"
    };
    if let Some(group) = c.get(3) {
        for part in group.as_str().split(',') {
            let range = part.split(':').next().unwrap();
            if let Some((start, end)) = range.split_once('-') {
                if start.parse::<u64>().unwrap() > end.parse::<u64>().unwrap() {
                    return Err("作业数组范围不正确".into());
                }
            }
        }
    }
    Ok(JobId {
        base: c[1].into(),
        kind,
        array_task: c.get(2).map(|v| v.as_str().into()),
        component: c.get(5).map(|v| v.as_str().into()),
        command_id: if kind == "array-group" {
            format!("{}_[{}]", &c[1], &c[3])
        } else {
            value.into()
        },
    })
}
#[derive(Debug)]
struct JobInfo {
    id: String,
    owner: String,
    uid: String,
    array_job: Option<String>,
    array_task: Option<String>,
    het_job: Option<String>,
    het_offset: Option<String>,
    priority: Option<u64>,
}
impl JobInfo {
    fn matches(&self, requested: &JobId) -> bool {
        match requested.kind {
            "job" => {
                self.id == requested.base
                    || self.array_job.as_deref() == Some(&requested.base)
                    || self.het_job.as_deref() == Some(&requested.base)
            }
            "array-group" => self.array_job.as_deref() == Some(&requested.base),
            "array" => {
                self.array_job.as_deref() == Some(&requested.base)
                    && self.array_task == requested.array_task
            }
            "heterogeneous" => {
                self.het_job.as_deref() == Some(&requested.base)
                    && self.het_offset == requested.component
            }
            _ => false,
        }
    }
}
fn parse_job_info(output: &str) -> Result<Vec<JobInfo>, String> {
    if output.len() > MAX_OUTPUT {
        return Err("作业详情输出不正确".into());
    }
    let starts = re(r"(?m)^\s*JobId=")
        .find_iter(output)
        .map(|v| v.start())
        .collect::<Vec<_>>();
    if starts.is_empty() {
        return Err("作业不存在，或服务器没有返回可验证的作业详情".into());
    }
    let mut result = Vec::new();
    for (index, start) in starts.iter().enumerate() {
        let block = &output[*start..starts.get(index + 1).copied().unwrap_or(output.len())];
        let ids = re(r"(?m)^\s*JobId=([0-9]+)(?:\s|$)")
            .captures_iter(block)
            .map(|c| c[1].to_owned())
            .collect::<Vec<_>>();
        let owners = re(r"(?m)^\s*UserId=([^\s()]+)\(([0-9]+)\)(?:\s|$)")
            .captures_iter(block)
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .collect::<Vec<_>>();
        if ids.len() != 1 || owners.len() != 1 {
            return Err("无法可靠确认作业所属用户".into());
        }
        let field = |name: &str| -> Result<Option<String>, String> {
            let fields = re(&format!(r"(?:^|\s){}=([^\s]+)", regex::escape(name)))
                .captures_iter(block)
                .map(|c| c[1].to_owned())
                .collect::<Vec<_>>();
            if fields.len() > 1 {
                return Err("作业详情字段不明确".into());
            }
            Ok(fields.into_iter().next())
        };
        let priority = field("Priority")?
            .filter(|v| re(r"^[0-9]+$").is_match(v))
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v <= SAFE_INTEGER);
        result.push(JobInfo {
            id: ids[0].clone(),
            owner: owners[0].0.clone(),
            uid: owners[0].1.clone(),
            array_job: field("ArrayJobId")?,
            array_task: field("ArrayTaskId")?,
            het_job: field("HetJobId")?,
            het_offset: field("HetJobOffset")?,
            priority,
        });
    }
    Ok(result)
}
struct OwnedInfo {
    owner: String,
    uid: String,
    priority: Option<u64>,
}
fn assert_owned_info(output: &str, requested: &JobId, username: &str) -> Result<OwnedInfo, String> {
    let records = parse_job_info(output)?;
    if records.iter().any(|v| v.owner != username) {
        return Err("只能删除当前登录用户自己的作业".into());
    }
    if records.iter().map(|v| &v.uid).collect::<HashSet<_>>().len() != 1 {
        return Err("作业所属用户信息不一致".into());
    }
    if records.iter().any(|record| !record.matches(requested)) {
        return Err("服务器返回的作业 ID 与所选作业不一致".into());
    }
    let first = &records[0];
    Ok(OwnedInfo {
        owner: first.owner.clone(),
        uid: first.uid.clone(),
        priority: if records.iter().all(|v| v.priority == first.priority) {
            first.priority
        } else {
            None
        },
    })
}

fn job_log_paths<'a>(
    output: &'a str,
    id: &JobId,
    username: &str,
) -> Result<[Option<&'a str>; 2], String> {
    let records = parse_job_info(output)?;
    let [record] = records.as_slice() else {
        return Err("请先选择一个具体的 Slurm 作业任务".into());
    };
    if !record.matches(id) || record.owner != username {
        return Err("只能查看自己正在运行的 Slurm 作业日志".into());
    }
    let state_pattern = re(r"(?m)^[ \t]*JobState=([^\s]+)");
    let mut states = state_pattern.captures_iter(output);
    let state = states.next().and_then(|state| state.get(1)).map(|state| state.as_str());
    if state != Some("RUNNING") || states.next().is_some() {
        return Err("只能查看自己正在运行的 Slurm 作业日志".into());
    }
    // Multiline scontrol output gives each path its own line, including spaces.
    let path = |key: &str| -> Result<Option<&str>, String> {
        let mut fields = output
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix(key));
        let value = fields.next();
        if fields.next().is_some() || value.is_some_and(|value| value.chars().any(char::is_control)) {
            return Err("Slurm 返回的日志路径无法识别".into());
        }
        match value {
            None | Some("" | "(null)" | "None" | "N/A") => Ok(None),
            Some(value) if value.starts_with('/') => Ok(Some(value)),
            _ => Err("Slurm 返回的日志路径无法识别".into()),
        }
    };
    let stdout = path("StdOut=")?;
    Ok([stdout, path("StdErr=")?.or(stdout)])
}

const READ_JOB_LOG: &str = r#"path=$1
offset=$2
previous=$3
limit=$4
if [ ! -e "$path" ]; then printf 'MISSING\n'; exit; fi
if [ ! -f "$path" ] || [ ! -r "$path" ]; then printf 'UNREADABLE\n'; exit; fi
exec 3< "$path" || exit 1
[ -f /proc/self/fd/3 ] || exit 1
metadata=$(stat -Lc '%d:%i %s' -- /proc/self/fd/3) || exit 1
identity=${metadata% *}
size=${metadata##* }
if [ "$identity" != "$previous" ] || [ "$offset" -gt "$size" ] || [ "$((size - offset))" -gt "$limit" ]; then
    offset=$(( size > limit ? size - limit : 0 ))
    reset=1
else
    reset=0
fi
printf '%s %s %s\n' "$identity" "$offset" "$reset"
dd if=/proc/self/fd/3 iflag=skip_bytes,count_bytes skip="$offset" count="$((size - offset))" bs=65536 status=none | base64 -w0
"#;

fn job_log_file_id(value: &str) -> bool {
    value.split_once(':').is_some_and(|(device, inode)| {
        [device, inode].iter().all(|part| {
            !part.is_empty() && part.len() <= 20 && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    })
}

fn tres_value(tres: Option<&str>, key: &str) -> Option<String> {
    let raw = tres?.trim();
    if raw.is_empty() || raw == "(null)" || raw == "None" || raw == "N/A" {
        return None;
    }
    for entry in raw.split(',') {
        let entry = entry.trim();
        if let Some((k, v)) = entry.split_once('=') {
            if k.trim() == key {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_owned());
                }
            }
        }
    }
    None
}

fn extract_typed_tres_gpus(tres: Option<&str>) -> Option<(u64, String)> {
    let raw = tres?.trim();
    if raw.is_empty() || raw == "(null)" || raw == "None" || raw == "N/A" {
        return None;
    }
    let mut total = 0u64;
    let mut models = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if let Some(c) = re(r"(?i)^gres[/:]gpu:([A-Za-z0-9._-]+)=(\d+)$").captures(entry) {
            let count = c[2].parse::<u64>().unwrap_or(0);
            if count > 0 {
                total = total.saturating_add(count);
                models.push((c[1].to_owned(), count));
            }
        }
    }
    if models.is_empty() {
        return None;
    }
    let label = models
        .into_iter()
        .map(|(m, c)| format!("{m} × {c}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some((total, label))
}

fn parse_gpu_spec(
    tres_per_node: Option<&str>,
    tres_per_job: Option<&str>,
    tres_per_task: Option<&str>,
    tres_per_socket: Option<&str>,
    gres: Option<&str>,
    req_tres: Option<&str>,
    alloc_tres: Option<&str>,
    num_nodes: Option<u64>,
    num_tasks: Option<u64>,
) -> (Option<u64>, String) {
    let extract = |source: Option<&str>, mult: u64| -> Option<(u64, Vec<(String, u64)>)> {
        let raw = source?.trim();
        if raw.is_empty() || raw == "(null)" || raw == "None" || raw == "N/A" {
            return None;
        }
        let mut total = 0u64;
        let mut models = Vec::new();
        for entry in raw.split(',') {
            let entry = entry.trim();
            // Match gres/gpu:rtx_4090:2, gres:gpu:rtx_4090:2, gres/gpu:1, gpu:a100:4(IDX:...), gres/gpu=1
            if let Some(c) = re(r"(?i)^(?:gres[/:])?gpu(?::([A-Za-z0-9._-]+))?[:=](\d+)(?:\(|$)").captures(entry) {
                let count = c[2].parse::<u64>().unwrap_or(0);
                let scaled = count.saturating_mul(mult.max(1));
                total = total.saturating_add(scaled);
                if let Some(model) = c.get(1).map(|m| m.as_str()).filter(|m| !m.is_empty()) {
                    models.push((model.to_owned(), scaled));
                }
            }
        }
        if total == 0 {
            return None;
        }
        Some((total, models))
    };

    let nodes = num_nodes.unwrap_or(1).max(1);
    let tasks = num_tasks.unwrap_or(1).max(1);

    // 1. Prefer typed GPU entries directly from AllocTRES / ReqTRES (exact total counts, no multiplier guessing).
    let typed_from_tres = extract_typed_tres_gpus(alloc_tres)
        .or_else(|| extract_typed_tres_gpus(req_tres));
    let total_from_tres = tres_value(alloc_tres, "gres/gpu")
        .or_else(|| tres_value(req_tres, "gres/gpu"))
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| typed_from_tres.as_ref().map(|(t, _)| *t));

    if let Some((typed_total, typed_label)) = typed_from_tres {
        let count = total_from_tres.unwrap_or(typed_total);
        return (Some(count), typed_label);
    }

    // 2. Fall back to TresPer* / Gres for model name, reconciling single-model count with TRES total.
    let detail = extract(tres_per_node, nodes)
        .or_else(|| extract(tres_per_job, 1))
        .or_else(|| extract(tres_per_task, tasks))
        .or_else(|| extract(tres_per_socket, nodes))
        .or_else(|| extract(gres, nodes));

    match (total_from_tres, detail) {
        (Some(total), Some((_, models))) if !models.is_empty() => {
            let label = if models.len() == 1 {
                format!("{} × {total}", models[0].0)
            } else {
                models
                    .into_iter()
                    .map(|(m, c)| format!("{m} × {c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            (Some(total), label)
        }
        (Some(total), _) => (Some(total), total.to_string()),
        (None, Some((total, models))) => {
            let label = if !models.is_empty() {
                models
                    .into_iter()
                    .map(|(m, c)| format!("{m} × {c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                total.to_string()
            };
            (Some(total), label)
        }
        (None, None) => (Some(0), "0".into()),
    }
}

fn parse_job_resources(output: &str, id: &JobId, row: &Value) -> Result<Value, String> {
    if output.len() > MAX_OUTPUT {
        return Err("作业详情输出不正确".into());
    }
    let starts = re(r"(?m)^\s*JobId=")
        .find_iter(output)
        .map(|v| v.start())
        .collect::<Vec<_>>();
    if starts.is_empty() {
        return Err("作业不存在，或服务器没有返回可验证的作业详情".into());
    }
    let blocks: Vec<&str> = starts
        .iter()
        .enumerate()
        .map(|(idx, start)| &output[*start..starts.get(idx + 1).copied().unwrap_or(output.len())])
        .collect();

    let field_in = |block: &str, name: &str| -> Option<String> {
        let val = re(&format!(r"(?:^|\s){}=([^\s]+)", regex::escape(name)))
            .captures(block)
            .map(|c| c[1].trim().to_owned())?;
        if val.is_empty() || matches!(val.as_str(), "(null)" | "None" | "N/A") {
            None
        } else {
            Some(val)
        }
    };

    // Match the exact block for this job / array task / array group.
    let selected = blocks
        .iter()
        .copied()
        .find(|block| {
            let b_id = field_in(block, "JobId");
            let b_arr = field_in(block, "ArrayJobId");
            let b_task = field_in(block, "ArrayTaskId");
            let b_het = field_in(block, "HetJobId");
            let b_off = field_in(block, "HetJobOffset");
            match id.kind {
                "array-group" => {
                    b_arr.as_deref() == Some(id.base.as_str())
                        && b_task.as_deref().is_some_and(|task| {
                            let range = task.trim_matches(['[', ']']).split('%').next().unwrap_or("");
                            id.command_id == format!("{}_[{}]", id.base, range)
                        })
                }
                "array" => {
                    b_arr.as_deref() == Some(id.base.as_str())
                        && b_task.as_deref() == id.array_task.as_deref()
                }
                "heterogeneous" => {
                    b_het.as_deref() == Some(id.base.as_str())
                        && b_off.as_deref() == id.component.as_deref()
                }
                _ => b_id.as_deref() == Some(id.base.as_str()),
            }
        })
        .ok_or("作业不存在，或服务器没有返回可验证的作业详情")?;

    let req_tres = field_in(selected, "ReqTRES");
    let alloc_tres = field_in(selected, "AllocTRES");
    let tres_per_node = field_in(selected, "TresPerNode");
    let tres_per_job = field_in(selected, "TresPerJob");
    let tres_per_task = field_in(selected, "TresPerTask");
    let tres_per_socket = field_in(selected, "TresPerSocket");
    let gres = field_in(selected, "Gres");

    let num_nodes = field_in(selected, "NumNodes")
        .and_then(|v| v.split('-').next().and_then(|n| n.parse::<u64>().ok()))
        .or_else(|| row["nodes"].as_u64());
    let num_cpus = tres_value(alloc_tres.as_deref(), "cpu")
        .or_else(|| tres_value(req_tres.as_deref(), "cpu"))
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| {
            field_in(selected, "NumCPUs")
                .and_then(|v| v.split('-').next().and_then(|n| n.parse::<u64>().ok()))
        });
    let num_tasks = field_in(selected, "NumTasks").and_then(|v| v.parse::<u64>().ok());
    let cpus_per_task = field_in(selected, "CPUs/Task").and_then(|v| v.parse::<u64>().ok());
    let cpus_per_tres = field_in(selected, "CpusPerTres");

    let (gpu_count, gpu_label) = parse_gpu_spec(
        tres_per_node.as_deref(),
        tres_per_job.as_deref(),
        tres_per_task.as_deref(),
        tres_per_socket.as_deref(),
        gres.as_deref(),
        req_tres.as_deref(),
        alloc_tres.as_deref(),
        num_nodes,
        num_tasks,
    );

    let min_mem_node = field_in(selected, "MinMemoryNode");
    let min_mem_cpu = field_in(selected, "MinMemoryCPU");
    let min_mem_tres = field_in(selected, "MinMemoryTRES");
    let mem_per_tres = field_in(selected, "MemPerTres");
    let mem_total = tres_value(alloc_tres.as_deref(), "mem")
        .or_else(|| tres_value(req_tres.as_deref(), "mem"))
        .or_else(|| {
            // Only scale a per-node minimum for a known, fixed node count.
            let nodes = match field_in(selected, "NumNodes") {
                Some(n) => n.parse::<u64>().ok()?,
                None => num_nodes?,
            };
            let parts = re(r"^([1-9][0-9]*)([KMGTPkmgtp]?)$").captures(min_mem_node.as_deref()?)?;
            let total = parts[1].parse::<u64>().ok()?.checked_mul(nodes)?;
            (total > 0).then(|| format!("{total}{}", &parts[2]))
        });

    let partition = field_in(selected, "Partition")
        .unwrap_or_else(|| row["partition"].as_str().unwrap_or("").to_owned());
    let time_limit = field_in(selected, "TimeLimit");
    let account = field_in(selected, "Account");
    let qos = field_in(selected, "QOS");
    let submit_time = field_in(selected, "SubmitTime");
    let node_list = field_in(selected, "NodeList")
        .unwrap_or_else(|| row["nodeList"].as_str().unwrap_or("").to_owned());
    let gpu_indices = row.get("gpuIndices").cloned().unwrap_or(Value::Null);

    Ok(json!({
        "jobId": row["id"],
        "name": row["name"],
        "user": row["user"],
        "partition": partition,
        "stateCode": row["stateCode"],
        "stateLabel": row["stateLabel"],
        "stateTone": row["stateTone"],
        "nodeList": node_list,
        "nodes": num_nodes,
        "gpu": {
            "count": gpu_count,
            "label": gpu_label,
            "indices": gpu_indices,
        },
        "cpu": {
            "count": num_cpus,
            "numTasks": num_tasks,
            "cpusPerTask": cpus_per_task,
            "cpusPerTres": cpus_per_tres,
        },
        "memory": {
            "total": mem_total,
            "minPerNode": min_mem_node,
            "minPerTres": min_mem_tres,
            "minPerCpu": min_mem_cpu,
            "perTres": mem_per_tres,
        },
        "timeLimit": time_limit,
        "account": account,
        "qos": qos,
        "reqTres": req_tres,
        "allocTres": alloc_tres,
        "tresPerNode": tres_per_node,
        "submitTime": submit_time,
    }))
}

#[cfg(test)]
mod slurm_extra_tests {
    use super::*;

    #[test]
    fn slurm_reason_translates_nodes_down_drained_sentence_without_duplicating_unknown() {
        assert_eq!(
            translate_reason(
                "Nodes required for job are DOWN, DRAINED or reserved for jobs in higher priority partitions"
            ),
            "所需节点已停机、排空或已被高优先级分区预留"
        );
        assert_eq!(
            translate_reason(
                "Nodes_required_for_job_are_DOWN,_DRAINED_or_reserved_for_jobs_in_higher_priority_partitions"
            ),
            "所需节点已停机、排空或已被高优先级分区预留"
        );
        assert_eq!(
            translate_reason(
                "Nodes required for job are DOWN, DRAINED or reserved for jobs in higher priority partitions,UnavailableNodes:node01"
            ),
            "所需节点已停机、排空或已被高优先级分区预留；不可用节点：node01"
        );
        assert_eq!(
            translate_reason("Some unknown reason, second part"),
            "未知原因"
        );
    }

    #[test]
    fn resource_groups_require_exact_ranges_and_scale_only_per_node_memory() {
        let output = "JobId=42 ArrayJobId=42 ArrayTaskId=0-2 NumNodes=1 MinMemoryNode=1G\nJobId=43 ArrayJobId=42 ArrayTaskId=3-6%2 NumNodes=4 MinMemoryNode=32G";
        let row = json!({});
        let id = validate_job_id("42_[3-6%2]").unwrap();
        let data = parse_job_resources(output, &id, &row).unwrap();
        assert_eq!(data["memory"]["total"], "128G");
        assert_eq!(data["memory"]["minPerNode"], "32G");
        assert!(parse_job_resources(output, &validate_job_id("42_[7-8]").unwrap(), &row).is_err());
        for field in ["NumNodes=2-4 MinMemoryNode=32G", "MinMemoryTRES=32G", "MinMemoryCPU=2G"] {
            let data = parse_job_resources(&format!("JobId=42 {field}"), &validate_job_id("42").unwrap(), &row).unwrap();
            assert!(data["memory"]["total"].is_null());
        }
    }

    #[test]
    fn parse_job_resources_handles_pd_running_and_typed_array_gpu_jobs() {
        let scontrol_pd = r#"JobId=7974 JobName=qW3-8
   UserId=yangxuan(1017) GroupId=yangxuan(1017)
   Priority=1597 Account=lab QOS=idle
   JobState=PENDING Reason=Resources Dependency=(null)
   TimeLimit=12:00:00 SubmitTime=2026-12-23T12:00:00
   Partition=idle NodeList=
   NumNodes=1 NumCPUs=8 NumTasks=1 CPUs/Task=8
   ReqTRES=cpu=8,mem=64G,node=1,billing=1,gres/gpu=1
   AllocTRES=(null)
   MinMemoryTRES=32G
   TresPerNode=gres/gpu:1
   CpusPerTres=gpu:8
   MemPerTres=gpu:32768
"#;
        let row = json!({"id":"7974","name":"qW3-8","user":"yangxuan","partition":"idle","stateCode":"PD","stateLabel":"排队等待","stateTone":"pending","nodes":1,"nodeList":""});
        let id = validate_job_id("7974").unwrap();
        let res = parse_job_resources(scontrol_pd, &id, &row).unwrap();
        assert_eq!(res["gpu"]["count"], 1);
        assert_eq!(res["gpu"]["label"], "1");
        assert_eq!(res["cpu"]["count"], 8);
        assert_eq!(res["cpu"]["cpusPerTask"], 8);
        assert_eq!(res["memory"]["total"], "64G");
        assert!(res["memory"]["minPerNode"].is_null());
        assert_eq!(res["memory"]["minPerTres"], "32G");
        assert_eq!(res["timeLimit"], "12:00:00");
        assert_eq!(res["account"], "lab");
        assert_eq!(res["qos"], "idle");

        let scontrol_arr = r#"JobId=7965 ArrayJobId=7965 ArrayTaskId=0-3%4 JobName=Evo914
   UserId=chenglc(1005) GroupId=chenglc(1005)
   Account=lab QOS=normal
   JobState=PENDING TimeLimit=1-00:00:00
   Partition=normal NodeList=
   NumNodes=1 NumCPUs=8 NumTasks=1 CPUs/Task=8
   ReqTRES=cpu=8,mem=64G,node=1,gres/gpu=1
   AllocTRES=(null)
   TresPerNode=gres/gpu:rtx_4090:1
"#;
        let arr_row = json!({"id":"7965_[0-3%4]","name":"Evo914","user":"chenglc","partition":"normal","stateCode":"PD","stateLabel":"排队等待","stateTone":"pending","nodes":1,"nodeList":""});
        let arr_id = validate_job_id("7965_[0-3%4]").unwrap();
        let arr_res = parse_job_resources(scontrol_arr, &arr_id, &arr_row).unwrap();
        assert_eq!(arr_res["gpu"]["count"], 1);
        assert_eq!(arr_res["gpu"]["label"], "rtx_4090 × 1");
        assert_eq!(arr_res["cpu"]["count"], 8);
        assert_eq!(arr_res["memory"]["total"], "64G");

        // Slurm 22.05+ colon syntax (gres:gpu:...) and typed AllocTRES/ReqTRES + count reconciliation
        let (cnt1, lbl1) = parse_gpu_spec(
            Some("gres:gpu:rtx_4090:2"),
            None,
            None,
            None,
            None,
            Some("cpu=16,mem=64G,gres/gpu=2"),
            None,
            Some(1),
            Some(1),
        );
        assert_eq!((cnt1, lbl1.as_str()), (Some(2), "rtx_4090 × 2"));

        let (cnt2, lbl2) = parse_gpu_spec(
            None,
            None,
            Some("gres/gpu:a100:1"),
            None,
            None,
            Some("cpu=32,mem=128G,gres/gpu=4"),
            Some("cpu=32,mem=128G,gres/gpu=4,gres/gpu:a100=4"),
            Some(1),
            None,
        );
        assert_eq!((cnt2, lbl2.as_str()), (Some(4), "a100 × 4"));

        let (cnt3, lbl3) = parse_gpu_spec(
            None,
            None,
            Some("gres/gpu:a100:1"),
            None,
            None,
            Some("cpu=32,mem=128G,gres/gpu=4"),
            None,
            Some(1),
            None,
        );
        assert_eq!((cnt3, lbl3.as_str()), (Some(4), "a100 × 4"));
    }
}

fn job_log_response(output: &str, shared: bool) -> Result<Value, String> {
    let (header, data) = output.split_once('\n').ok_or("Slurm 日志读取结果无效")?;
    let status = match header {
        "MISSING" => "missing",
        "UNREADABLE" => "unreadable",
        _ => {
            let mut fields = header.split_whitespace();
            let file_id = fields
                .next()
                .filter(|value| job_log_file_id(value))
                .ok_or("Slurm 日志读取结果无效")?;
            let start: u64 = fields
                .next()
                .and_then(|value| value.parse().ok())
                .ok_or("Slurm 日志读取结果无效")?;
            let reset = match fields.next() {
                Some("1") => true,
                Some("0") => false,
                _ => return Err("Slurm 日志读取结果无效".into()),
            };
            let length = STANDARD.decode(data).map_err(|_| "Slurm 日志读取结果无效")?.len() as u64;
            if fields.next().is_some()
                || length > JOB_LOG_LIMIT as u64
                || start.saturating_add(length) > SAFE_INTEGER
            {
                return Err("Slurm 日志读取结果无效".into());
            }
            return Ok(json!({
                "status": "ready", "data": data, "cursor": {"fileId": file_id, "offset": start + length},
                "reset": reset, "truncated": reset && start > 0, "shared": shared,
            }));
        }
    };
    Ok(json!({"status": status, "shared": shared}))
}
fn home_path(username: &str) -> Result<String, String> {
    if username.is_empty()
        || username.chars().count() > 80
        || [".", ".."].contains(&username)
        || username
            .chars()
            .any(|v| v == '/' || v == '\\' || v.is_control())
    {
        return Err("用户名无法用于个人目录统计".into());
    }
    Ok(format!("/home/{username}"))
}
fn valid_uid(uid: u64, root: bool) -> Result<(), String> {
    if uid > u32::MAX as u64 || (!root && uid == 0) {
        Err("用户 UID 不正确或不允许清理 root 的临时文件".into())
    } else {
        Ok(())
    }
}
const UID_HEADER: &str = "uid=$(id -u) || exit 1\ncase \"$uid\" in ''|*[!0-9]*) exit 1 ;; esac";
// Outside the shell exit-code range, so skipped roots cannot hide a failed scan.
const SCAN_SKIPPED: u64 = 256;
fn scan_row(label: &str, root: &str, follow_root: bool) -> String {
    let output = r#"-uid "$uid" -printf 'ENTRY\t%D\t%i\t%b\t%y\n'"#;
    // Skip every inaccessible directory, including ones owned by this user.
    // Own entries in readable shared directories still count, without following links.
    let predicate = format!(
        r#"\( -type d \( ! -readable -o ! -executable \) -prune \) -o \( {output} \)"#
    );
    let root = quote(root);
    let header=format!("if [ ! -r {root} ] || [ ! -x {root} ]; then\n  printf '{label}\\t0\\t0\\t0\\t{SCAN_SKIPPED}\\n'\nelse\nprintf '{label}\\t'\n{{ {{ LC_ALL=C find {} {root} -xdev -mindepth 1 {predicate}; printf 'EXIT\\t%s\\n' \"$?\"; }}",if follow_root{"-H"}else{"-P"});
    // Inaccessible FUSE mounts can fail stat before find evaluates -prune.
    // Classify stderr separately so filenames cannot become numeric records.
    format!(
        "{header}{}",
        r#" 2>&1 1>&3 | LC_ALL=C awk '/^find: .*: (Permission denied|Operation not permitted)$/ { denied = 1; next } { other = 1 } END { printf "ACCESS\t%d\t%d\n", denied, other }'; } 3>&1 | awk -F '\t' '
$1 == "ENTRY" { if (!seen[$2 ":" $3]++) bytes += $4 * 512; entries++; if ($5 == "f" || $5 == "l") candidates++ }
$1 == "EXIT" { code = $2; finished = 1 }
$1 == "ACCESS" { denied = $2; other = $3 }
END { if (code == 1 && denied && !other) code = 0; if (other && code == 0) code = 1; printf "%.0f\t%d\t%d\t%d\n", bytes, entries, candidates, finished ? code : 99 }'
fi"#
    )
}
fn build_storage_scan(username: &str) -> Result<String, String> {
    Ok(format!(
        "# Lion storage scan v1\n{UID_HEADER}\nprintf 'LION_STORAGE_V1\\t%s\\n' \"$uid\"\n{}\n{}",
        scan_row("HOME", &home_path(username)?, true),
        scan_row("TMP", "/tmp", false)
    ))
}
fn build_tmp_preview() -> String {
    format!("# Lion tmp preview v1\n{UID_HEADER}\n{}\nprintf 'LION_TMP_PREVIEW_V1\\t%s\\n' \"$uid\"\n{}",TMP_ROOT_CHECK,scan_row("TMP","/tmp",false))
}
const TMP_ROOT_CHECK: &str = r#"if [ -L /tmp ] || [ ! -d /tmp ]; then printf '临时目录不是可安全清理的实际目录\n' >&2; exit 1; fi"#;
fn cleanup_round(directories_only: bool) -> String {
    let types = if directories_only {
        "-type d -empty"
    } else {
        r"\( -type f -o -type l \)"
    };
    let remove=format!("uid=\"$1\"; shift\nfind -P \"$@\" -maxdepth 0 -uid \"$uid\" {types} -delete -printf 'DELETED\\n'");
    let body = format!(
        r#"{{ find -P /tmp -xdev -mindepth 1 \( -type d ! -uid "$uid" \( ! -readable -o ! -executable \) -prune \) -o \( -uid "$uid" {types} -execdir /bin/sh -c {} lion-tmp "$uid" {{}} + -prune \); printf 'EXIT\t%s\n' "$?"; }}"#,
        quote(&remove)
    );
    format!(
        "{body}{}",
        r#" | awk -F '\t' '
$1 == "DELETED" { count++ }
$1 == "EXIT" { code = $2; finished = 1 }
END { printf "%d %d\n", count, finished ? code : 99 }'"#
    )
}
fn build_tmp_cleanup(uid: u64) -> Result<String, String> {
    valid_uid(uid, false)?;
    let header=format!("# Lion tmp cleanup v1\nPATH=/usr/bin:/bin\nexport PATH\n{UID_HEADER}\nif [ \"$uid\" != '{uid}' ] || [ \"$uid\" = 0 ]; then printf '用户 UID 已变化或禁止清理 root 临时文件\\n' >&2; exit 1; fi\n{TMP_ROOT_CHECK}\nprintf 'LION_TMP_CLEANUP_V1\\t%s\\n' \"$uid\"\ntotal=0\nresult=$({})\n",cleanup_round(false));
    let tail = r#"case "$result" in ''|*[!0-9' ']*) exit 1 ;; esac
set -- $result
if [ "$#" != 2 ]; then exit 1; fi
total=$1
status=$2
round=0
if [ "$status" = 0 ]; then
  while [ "$round" -lt 128 ]; do
    round=$((round + 1))
    if [ -L /tmp ] || [ ! -d /tmp ]; then status=1; break; fi
    result=$(__DIRECTORIES__)
    case "$result" in ''|*[!0-9' ']*) exit 1 ;; esac
    set -- $result
    if [ "$#" != 2 ]; then exit 1; fi
    total=$((total + $1))
    status=$2
    if [ "$status" != 0 ] || [ "$1" = 0 ]; then break; fi
    if [ "$round" = 128 ]; then status=2; fi
  done
fi
printf 'RESULT\t%s\t%s\n' "$total" "$status""#;
    Ok(header + &tail.replace("__DIRECTORIES__", &cleanup_round(true)))
}
fn numeric(value: &str) -> Result<u64, String> {
    if !re(r"^(?:0|[1-9][0-9]*)$").is_match(value) {
        return Err("空间统计输出格式不正确".into());
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|v| *v <= SAFE_INTEGER)
        .ok_or_else(|| "空间统计数值超出范围".into())
}
fn storage_rows(
    output: &str,
    marker: &str,
    labels: &[&str],
) -> Result<(u64, Vec<Vec<u64>>), String> {
    if output.len() > 4096 {
        return Err("空间统计输出不正确".into());
    }
    let mut lines = output.trim().lines();
    let header = lines.next().unwrap_or("").split('\t').collect::<Vec<_>>();
    if header.len() != 2 || header[0] != marker {
        return Err("空间统计输出不完整".into());
    }
    let uid = numeric(header[1])?;
    valid_uid(uid, true)?;
    let mut data = Vec::new();
    for label in labels {
        let fields = lines
            .next()
            .ok_or("空间统计输出不完整")?
            .split('\t')
            .collect::<Vec<_>>();
        if fields[0] != *label || fields.len() != if *label == "RESULT" { 3 } else { 5 } {
            return Err("空间统计输出格式不正确".into());
        }
        data.push(
            fields[1..]
                .iter()
                .map(|v| numeric(v))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    if lines.next().is_some() {
        return Err("空间统计输出不完整".into());
    }
    Ok((uid, data))
}
fn scan_result(values: &[u64]) -> Result<(Option<u64>, u64, bool), String> {
    let bytes = values[0];
    let entries = values[1];
    let files = values[2];
    let exit = values[3];
    match exit {
        SCAN_SKIPPED if bytes == 0 && entries == 0 && files == 0 => return Ok((None, 0, false)),
        127 => return Err("服务器缺少 GNU find，无法统计个人空间".into()),
        126 => return Err("服务器不允许执行空间统计工具".into()),
        256.. => return Err("空间统计返回了无效退出码".into()),
        _ => {}
    }
    if files > entries {
        return Err("空间统计文件数量不正确".into());
    }
    Ok((
        if exit != 0 && entries == 0 {
            None
        } else {
            Some(bytes)
        },
        files,
        exit != 0,
    ))
}
fn parse_storage_scan(output: &str, username: &str) -> Result<Value, String> {
    let (uid, rows) = storage_rows(output, "LION_STORAGE_V1", &["HOME", "TMP"])?;
    let (home, _, home_partial) = scan_result(&rows[0])?;
    let (tmp, _, tmp_partial) = scan_result(&rows[1])?;
    // Skipped roots show a dash and contribute zero. Other traversal failures
    // retain the existing partial-result handling.
    let tmp_partial = tmp_partial && tmp.is_some();
    let total = home
        .or_else(|| (rows[0][3] == SCAN_SKIPPED).then_some(0))
        .map(|bytes| {
            bytes
                .checked_add(tmp.unwrap_or(0))
                .filter(|v| *v <= SAFE_INTEGER)
                .ok_or("空间占用合计超出范围")
        })
        .transpose()?;
    let mut warnings = Vec::new();
    if home_partial {
        warnings.push("个人目录部分内容无法读取，统计可能不完整");
    }
    if tmp_partial {
        warnings.push("/tmp 部分目录无法读取，统计仅包括当前可访问内容");
    }
    Ok(
        json!({"uid":uid,"homePath":home_path(username)?,"homeBytes":home,"tmpBytes":tmp,"totalBytes":total,"partial":home_partial||tmp_partial,"warnings":warnings}),
    )
}
fn parse_tmp_preview(output: &str) -> Result<Value, String> {
    let (uid, rows) = storage_rows(output, "LION_TMP_PREVIEW_V1", &["TMP"])?;
    let (bytes, count, partial) = scan_result(&rows[0])?;
    Ok(
        json!({"uid":uid,"bytes":bytes,"fileCount":count,"partial":partial,"warnings":if partial{vec!["/tmp 部分目录无法读取，只清理当前可访问的本人文件"]}else{vec![]}}),
    )
}
fn parse_tmp_cleanup(output: &str) -> Result<Value, String> {
    let (uid, rows) = storage_rows(output, "LION_TMP_CLEANUP_V1", &["RESULT"])?;
    let count = rows[0][0];
    let partial = rows[0][1] != 0;
    Ok(
        json!({"uid":uid,"deletedCount":count,"partial":partial,"cleanupStatus":if partial{"partial"}else{"complete"},"warnings":if partial{vec!["部分文件无法清理，可能存在权限限制或文件正在变化"]}else{vec![]}}),
    )
}

pub fn blank_gpu(options: &Value) -> Value {
    let normalized = normalize_gpu(options);
    let mine = normalized["scope"] == "mine";
    json!({"scope":normalized["scope"],"effectiveScope":if mine{"mine"}else{"all"},"scopeMode":if mine{"user-process"}else{"node"},"autoSwitchedToMine":false,"jobCount":0,"probedJobCount":0,"totalJobCount":0,"partial":false,"ownershipUnknown":false,"jobGpuStatus":null,"status":"unknown","availability":"unknown","availabilityReason":null,"availabilityCheckedAt":null,
      "cards":[],"idleCount":0,"total":0,"lastUpdated":null,"nextPollAt":null,"intervalSec":normalize_gpu(options)["intervalSec"],"initialConfirming":false})
}
pub fn blank_slurm(scope: &str) -> Value {
    json!({"availability":"unknown","status":"unknown","scope":if scope=="all" {"all"} else {"mine"},"jobs":[],
        "lastUpdated":null,"nextPollAt":null,"intervalSec":SLURM_INTERVAL_SEC,"error":null,"availabilityReason":null})
}
pub fn blank_storage(username: &str) -> Value {
    json!({"status":"unknown","homePath":home_path(username).unwrap_or_default(),"homeBytes":null,"tmpBytes":null,"totalBytes":null,
      "lastUpdated":null,"nextPollAt":null,"intervalSec":300,"error":null,"warnings":[],"partial":false})
}

#[derive(Clone, Debug)]
struct QueryError {
    message: String,
    output: String,
    stdout: String,
    stderr: String,
    exit: Option<u32>,
    gpu_rows: Option<Vec<Value>>,
    detected: bool,
}
impl QueryError {
    fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            output: message.clone(),
            stdout: String::new(),
            stderr: String::new(),
            message,
            exit: None,
            gpu_rows: None,
            detected: false,
        }
    }
}
#[derive(Clone)]
struct Confirmation {
    purpose: &'static str,
    job_id: String,
    owner: String,
    uid: String,
    expires: u64,
    epoch: u64,
}

fn running_for_user(jobs: &[Value], user: &str) -> Vec<Value> {
    jobs.iter()
        .filter(|j| j["user"] == user && matches!(j["stateCode"].as_str(), Some("R" | "RUNNING")))
        .cloned()
        .collect()
}

fn has_no_node_gpu(node: &Value) -> bool {
    matches!(
        node["availability"].as_str(),
        Some("absent" | "unavailable")
    ) || (node["status"] == "ready" && node["total"] == 0)
}
fn gpu_scope(options: &Value, slurm: bool, node: &Value, session_all: bool) -> &'static str {
    if slurm && has_no_node_gpu(node) && !session_all {
        return "slurm-job";
    }
    if options["scope"] == "mine" {
        if slurm {
            "slurm-job"
        } else {
            "user-process"
        }
    } else {
        "node"
    }
}
fn scope_state(state: &mut Value, options: &Value, mode: &str, user: &str) {
    merge(
        state,
        json!({"scope":options["scope"],"effectiveScope":if mode=="node"{"all"}else{"mine"},"scopeMode":mode,"autoSwitchedToMine":mode=="slurm-job"&&options["scope"]!="mine","jobGpuStatus":null,"jobCount":0,"probedJobCount":0,"totalJobCount":0,"partial":false,"ownershipUnknown":false}),
    );
    if mode == "user-process" {
        if state["processError"].is_string() {
            merge(
                state,
                json!({"ownershipUnknown":true,"partial":true,"cards":[],"total":0,"idleCount":0}),
            );
            return;
        }
        if let Some(cards) = state["cards"].as_array_mut() {
            let is_owned = |c: &Value| {
                c["processes"].as_array().is_some_and(|ps| {
                    ps.iter().any(|p| {
                        p["isOwn"] == true
                            || (p["isOwn"].is_null() && !user.is_empty() && p["username"] == user)
                    })
                })
            };
            let has_unresolved = cards.iter().any(|c| {
                !is_owned(c)
                    && (c["processesKnown"] == false
                        || c["processes"].as_array().is_some_and(|ps| {
                            ps.iter().any(|p| {
                                p["isOwn"].is_null()
                                    && p["username"].as_str().is_none_or(str::is_empty)
                            })
                        }))
            });
            cards.retain(is_owned);
            let total = cards.len();
            let idle = cards.iter().filter(|c| c["idle"] == true).count();
            state["total"] = json!(total);
            state["idleCount"] = json!(idle);
            if has_unresolved {
                state["ownershipUnknown"] = json!(true);
                state["partial"] = json!(true);
            }
        }
    }
}
// The queue combines GPU indices across nodes. Only a single-node allocation
// on this exact host can be joined to a node sample without another SSH call.
fn cached_job_view(state: &mut Value, jobs: &[Value], host: &str) {
    let mut cards = Vec::new();
    for card in state["cards"].as_array().into_iter().flatten() {
        let Some(job) = jobs.iter().find(|job| {
            !host.is_empty()
                && job["nodes"] == 1
                && job["nodeList"] == host
                && job["gpuIndices"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&card["index"]))
        }) else {
            continue;
        };
        let mut card = card.clone();
        merge(
            &mut card,
            json!({"source":"slurm-job","jobId":job["id"],
            "jobName":job["name"],"nodeName":host}),
        );
        for field in ["processes", "computeProcesses"] {
            if let Some(processes) = card[field].as_array_mut() {
                for process in processes {
                    process["canStop"] = json!(false);
                }
            }
        }
        cards.push(card);
    }
    let idle = cards.iter().filter(|card| card["idle"] == true).count();
    merge(
        state,
        json!({"jobCount":jobs.len(),"totalJobCount":jobs.len(),
        "idleCount":idle,"total":cards.len(),"cards":cards}),
    );
}

// Expand a bounded, simple Slurm hostlist. Unknown syntax falls back to Slurm's own selection.
fn job_nodes(list: &str, count: u64) -> Option<Vec<String>> {
    let mut nodes = vec![];
    let mut rest = list;
    let valid = re(r"^[a-zA-Z0-9_.][a-zA-Z0-9_.-]*$");
    while !rest.is_empty() {
        let i = rest.find([',', '[']).unwrap_or(rest.len());
        let prefix = &rest[..i];
        if !valid.is_match(prefix) {
            return None;
        }
        rest = &rest[i..];
        if let Some(tail) = rest.strip_prefix('[') {
            let (ranges, after) = tail.split_once(']')?;
            rest = after;
            for part in ranges.split(',') {
                let (a, b) = part.split_once('-').unwrap_or((part, part));
                if a.len() > 9 || b.len() > 9 {
                    return None;
                }
                let width = a.len();
                let start = a.parse::<u32>().ok()?;
                let end = b.parse::<u32>().ok()?;
                if start > end || end - start >= 128 {
                    return None;
                }
                for n in start..=end {
                    nodes.push(format!("{prefix}{n:0width$}"));
                    if nodes.len() > 128 {
                        return None;
                    }
                }
            }
        } else {
            nodes.push(prefix.into())
        }
        if nodes.len() > 128 {
            return None;
        }
        if !rest.is_empty() {
            rest = rest.strip_prefix(',')?
        }
    }
    (nodes.len() as u64 == count).then_some(nodes)
}
#[derive(Clone)]
struct JobProbe {
    id: String,
    name: String,
    node_count: usize,
    node_list: String,
    nodes: Option<Vec<String>>,
    invalid_node_count: bool,
    command: String,
}
async fn exec_with(
    executor: &Arc<dyn Executor>,
    cancel: &CancellationToken,
    command: &str,
    storage: bool,
) -> Result<String, QueryError> {
    if cancel.is_cancelled() {
        return Err(QueryError::new("SSH 未连接或连接已变化，请重新确认"));
    }
    let timeout = command_timeout(command, storage);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(QueryError::new("SSH 连接已断开")),
        result = executor.exec(command, timeout, if storage { 4096 } else { MAX_OUTPUT }) => result,
    };
    match result {
        Ok(output) if output.exit_code == Some(0) => Ok(output.stdout),
        Ok(output) => {
            let message = if output.stderr.trim().is_empty() {
                format!(
                    "查询失败（退出码 {}）",
                    output
                        .exit_code
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "未知".into())
                )
            } else {
                limited(output.stderr.trim())
            };
            Err(QueryError {
                output: format!("{}\n{}\n{}", output.stdout, output.stderr, message),
                stdout: output.stdout,
                stderr: output.stderr,
                message,
                exit: output.exit_code,
                gpu_rows: None,
                detected: false,
            })
        }
        Err(error) => Err(QueryError::new(error)),
    }
}
fn is_cpu_only_output(output: &str) -> bool {
    re(r#"(?i)no devices were found|nvidia-smi: (?:command )?not found|execve\(\): nvidia-smi: no such file|(?:^|[\s/])env:\s*['"‘]?nvidia-smi['"’]?:\s*no such file or directory"#)
        .is_match(output)
}
fn demux_labeled_lines(input: &str) -> BTreeMap<usize, Vec<String>> {
    let label = re(r"^\s*(\d+):(?: (.*)|)$");
    let mut grouped: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for line in input.lines() {
        if let Some(c) = label.captures(line) {
            if let Ok(rank) = c[1].parse::<usize>() {
                if rank < 4096 {
                    let body = c.get(2).map(|m| m.as_str()).unwrap_or("");
                    grouped.entry(rank).or_default().push(body.to_owned());
                }
            }
        }
    }
    grouped
}
fn rank_node_name(probe: &JobProbe, rank: usize) -> Option<String> {
    if let Some(nodes) = &probe.nodes {
        if nodes.len() == probe.node_count {
            if let Some(name) = nodes.get(rank) {
                return Some(name.clone());
            }
        }
    }
    if probe.node_count > 1 {
        Some(format!("node-{rank}"))
    } else if !probe.node_list.is_empty() {
        Some(probe.node_list.clone())
    } else {
        None
    }
}
fn rank_rows(
    probe: &JobProbe,
    rank: usize,
    user: &str,
    output: &str,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let (mut rows, mut processes, _) = parse_summary(output)?;
    let node_name = rank_node_name(probe, rank);
    for row in &mut rows {
        let uuid = if probe.node_count > 1 {
            format!("job-{}-r{rank}-GPU-{}", probe.id, row["index"])
        } else if let Some(node) = &node_name {
            format!("job-{}-{node}-GPU-{}", probe.id, row["index"])
        } else {
            format!("job-{}-GPU-{}", probe.id, row["index"])
        };
        for p in processes.iter_mut().filter(|p| p["uuid"] == row["uuid"]) {
            merge(
                p,
                json!({"uuid":uuid,"username":user,"canStop":false,"isOwn":true}),
            )
        }
        merge(
            row,
            json!({"uuid":uuid,"source":"slurm-job","jobId":probe.id,"jobName":probe.name,"nodeName":node_name}),
        );
    }
    Ok((rows, processes))
}
fn job_rows(
    probe: &JobProbe,
    user: &str,
    stdout: &str,
    stderr: &str,
    exit_ok: bool,
) -> Result<(Vec<Value>, Vec<Value>, bool), String> {
    let stdout_ranks = demux_labeled_lines(stdout);
    let stderr_ranks = demux_labeled_lines(stderr);
    if stdout_ranks.is_empty() && stderr_ranks.is_empty() {
        if is_cpu_only_output(stdout) || is_cpu_only_output(stderr) {
            let incomplete = probe.invalid_node_count || probe.node_count > 1;
            return Ok((Vec::new(), Vec::new(), incomplete));
        }
        if !exit_ok {
            return Err(if stderr.trim().is_empty() {
                "无法识别 nvidia-smi 状态表".into()
            } else {
                limited(stderr.trim())
            });
        }
        let (rows, processes) = rank_rows(probe, 0, user, stdout)?;
        let incomplete = probe.invalid_node_count || probe.node_count > 1;
        return Ok((rows, processes, incomplete));
    }

    let all_ranks: BTreeSet<usize> = stdout_ranks
        .keys()
        .chain(stderr_ranks.keys())
        .copied()
        .collect();
    let mut rows = Vec::new();
    let mut processes = Vec::new();
    let mut ok_ranks = HashSet::new();
    let mut rank_failed = false;
    let mut first_error = None;

    for rank in all_ranks {
        let out_text = stdout_ranks
            .get(&rank)
            .map(|lines| lines.join("\n"))
            .unwrap_or_default();
        let err_text = stderr_ranks
            .get(&rank)
            .map(|lines| lines.join("\n"))
            .unwrap_or_default();
        if !out_text.trim().is_empty() {
            if is_cpu_only_output(&out_text) || is_cpu_only_output(&err_text) {
                ok_ranks.insert(rank);
            } else {
                match rank_rows(probe, rank, user, &out_text) {
                    Ok((rank_rows, rank_procs)) => {
                        rows.extend(rank_rows);
                        processes.extend(rank_procs);
                        ok_ranks.insert(rank);
                    }
                    Err(e) => {
                        rank_failed = true;
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                    }
                }
            }
        } else if is_cpu_only_output(&err_text) {
            ok_ranks.insert(rank);
        } else {
            rank_failed = true;
            if first_error.is_none() && !err_text.trim().is_empty() {
                first_error = Some(limited(err_text.trim()));
            }
        }
    }

    if ok_ranks.is_empty() {
        return Err(first_error.unwrap_or_else(|| "无法识别 nvidia-smi 状态表".into()));
    }
    let valid_ok = ok_ranks.iter().filter(|r| **r < probe.node_count).count();
    let incomplete = probe.invalid_node_count || rank_failed || valid_ok < probe.node_count;
    Ok((rows, processes, incomplete))
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct BatchJobOutput {
    stdout: String,
    stderr: String,
    exit_code: Option<u32>,
}

fn build_job_batch_command(
    probes: &[JobProbe],
    nonce: &str,
    per_job_timeout_sec: u64,
) -> Result<String, String> {
    if probes.is_empty() {
        return Err("Slurm 作业信息格式不正确".into());
    }
    if nonce.is_empty() || nonce.len() > 64 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Slurm 作业信息格式不正确".into());
    }
    for probe in probes {
        if validate_job_id(&probe.id)?.kind == "array-group" {
            return Err("作业 ID 格式不正确".into());
        }
        if !(1..=4096).contains(&probe.node_count) {
            return Err("Slurm 作业信息格式不正确".into());
        }
    }
    let timeout_sec = per_job_timeout_sec.clamp(1, 300);
    let mut script = format!(
        "# Lion job gpu batch v1\n\
has_timeout=0\n\
command -v timeout >/dev/null 2>&1 && has_timeout=1\n\
run_job() {{\n\
  if [ \"$has_timeout\" = 1 ]; then\n\
    timeout {timeout_sec}s srun --jobid=\"$1\" --overlap -N\"$2\" -n\"$2\" --ntasks-per-node=1 --label /usr/bin/env nvidia-smi\n\
  else\n\
    srun --jobid=\"$1\" --overlap -N\"$2\" -n\"$2\" --ntasks-per-node=1 --label /usr/bin/env nvidia-smi\n\
  fi\n\
}}\n\
d=$(mktemp -d 2>/dev/null || true)\n\
if [ -n \"$d\" ] && [ -d \"$d\" ]; then\n\
  trap 'rm -rf \"$d\"' EXIT INT TERM\n"
    );
    for (i, probe) in probes.iter().enumerate() {
        script.push_str(&format!(
            "  ( run_job {} {} >\"$d/{i}.out\" 2>\"$d/{i}.err\"; printf '%s\\n' \"$?\" >\"$d/{i}.rc\" ) &\n",
            probe.id, probe.node_count
        ));
        if (i + 1) % JOB_BATCH_CONCURRENCY == 0 || i + 1 == probes.len() {
            script.push_str("  wait\n");
        }
    }
    let indices = (0..probes.len())
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    script.push_str(&format!(
        "  for i in {indices}; do\n\
    printf '__LION_JOB_{nonce}_START__ %s\\n' \"$i\"\n\
    [ -f \"$d/$i.out\" ] && cat \"$d/$i.out\"\n\
    printf '\\n__LION_JOB_{nonce}_ERR__ %s\\n' \"$i\"\n\
    [ -f \"$d/$i.err\" ] && cat \"$d/$i.err\"\n\
    rc=1\n\
    [ -f \"$d/$i.rc\" ] && IFS= read -r rc <\"$d/$i.rc\"\n\
    case \"$rc\" in ''|*[!0-9]*) rc=1 ;; esac\n\
    printf '\\n__LION_JOB_{nonce}_END__ %s %s\\n' \"$i\" \"$rc\"\n\
  done\n\
else\n\
  exec 3>&1\n"
    ));
    for (i, probe) in probes.iter().enumerate() {
        script.push_str(&format!(
            "  printf '__LION_JOB_{nonce}_START__ {i}\\n'\n\
  err=$(run_job {} {} 2>&1 1>&3 3>&-)\n\
  rc=$?\n\
  printf '\\n__LION_JOB_{nonce}_ERR__ {i}\\n%s\\n__LION_JOB_{nonce}_END__ {i} %s\\n' \"$err\" \"$rc\"\n",
            probe.id, probe.node_count
        ));
    }
    script.push_str("  exec 3>&-\nfi\n");
    Ok(script)
}

fn parse_job_batch_output(
    output: &str,
    nonce: &str,
    expected_count: usize,
) -> Vec<Option<BatchJobOutput>> {
    let mut results = vec![None; expected_count];
    if nonce.is_empty() || expected_count == 0 {
        return results;
    }
    let start_prefix = format!("__LION_JOB_{nonce}_START__ ");
    let err_prefix = format!("__LION_JOB_{nonce}_ERR__ ");
    let end_prefix = format!("__LION_JOB_{nonce}_END__ ");

    enum State {
        Idle,
        Stdout {
            idx: usize,
            lines: Vec<String>,
        },
        Stderr {
            idx: usize,
            stdout: String,
            lines: Vec<String>,
        },
    }

    let mut state = State::Idle;
    for raw_line in output.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        state = match state {
            State::Idle => {
                if let Some(rest) = line.strip_prefix(&start_prefix) {
                    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(idx) = rest.parse::<usize>() {
                            if idx < expected_count && results[idx].is_none() {
                                State::Stdout {
                                    idx,
                                    lines: Vec::new(),
                                }
                            } else {
                                State::Idle
                            }
                        } else {
                            State::Idle
                        }
                    } else {
                        State::Idle
                    }
                } else {
                    State::Idle
                }
            }
            State::Stdout { idx, mut lines } => {
                if let Some(rest) = line.strip_prefix(&err_prefix) {
                    if !rest.is_empty()
                        && rest.bytes().all(|b| b.is_ascii_digit())
                        && rest.parse::<usize>().ok() == Some(idx)
                    {
                        State::Stderr {
                            idx,
                            stdout: lines.join("\n"),
                            lines: Vec::new(),
                        }
                    } else {
                        lines.push(line.to_owned());
                        State::Stdout { idx, lines }
                    }
                } else {
                    lines.push(line.to_owned());
                    State::Stdout { idx, lines }
                }
            }
            State::Stderr {
                idx,
                stdout,
                mut lines,
            } => {
                if let Some(rest) = line.strip_prefix(&end_prefix) {
                    let mut parts = rest.split(' ');
                    let parsed = match (parts.next(), parts.next(), parts.next()) {
                        (Some(idx_s), Some(rc_s), None)
                            if !idx_s.is_empty()
                                && idx_s.bytes().all(|b| b.is_ascii_digit())
                                && !rc_s.is_empty()
                                && rc_s.bytes().all(|b| b.is_ascii_digit())
                                && idx_s.parse::<usize>().ok() == Some(idx) =>
                        {
                            rc_s.parse::<u32>().ok().map(|rc| (idx, rc))
                        }
                        _ => None,
                    };
                    if let Some((done_idx, rc)) = parsed {
                        results[done_idx] = Some(BatchJobOutput {
                            stdout,
                            stderr: lines.join("\n"),
                            exit_code: Some(rc),
                        });
                        State::Idle
                    } else {
                        lines.push(line.to_owned());
                        State::Stderr { idx, stdout, lines }
                    }
                } else {
                    lines.push(line.to_owned());
                    State::Stderr { idx, stdout, lines }
                }
            }
        };
    }
    results
}

fn interpret_batch_job_output(
    probe: &JobProbe,
    user: &str,
    entry: Option<BatchJobOutput>,
) -> Result<(Vec<Value>, Vec<Value>, bool), String> {
    let Some(entry) = entry else {
        return Err("查询失败（退出码 未知）".into());
    };
    let exit_ok = entry.exit_code == Some(0);
    if exit_ok {
        job_rows(probe, user, &entry.stdout, &entry.stderr, true)
    } else {
        let fallback_err = if !entry.stderr.trim().is_empty() {
            limited(entry.stderr.trim())
        } else if entry.exit_code == Some(124) {
            "远程指令执行超时".into()
        } else {
            format!(
                "查询失败（退出码 {}）",
                entry
                    .exit_code
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "未知".into())
            )
        };
        job_rows(probe, user, &entry.stdout, &entry.stderr, false).map_err(|_| fallback_err)
    }
}

async fn probe_one(
    executor: Arc<dyn Executor>,
    cancel: CancellationToken,
    probe: JobProbe,
    user: String,
) -> (JobProbe, Result<(Vec<Value>, Vec<Value>, bool), String>) {
    let parsed = match exec_with(&executor, &cancel, &probe.command, false).await {
        Ok(stdout) => job_rows(&probe, &user, &stdout, "", true),
        Err(e) => {
            let stderr = if e.stderr.is_empty() && e.stdout.is_empty() {
                e.output.as_str()
            } else {
                e.stderr.as_str()
            };
            job_rows(&probe, &user, &e.stdout, stderr, false).map_err(|_| e.message)
        }
    };
    (probe, parsed)
}
fn job_probes(jobs: &[Value]) -> Result<Vec<JobProbe>, String> {
    let mut probes = vec![];
    for job in jobs {
        let id = text(job, "id");
        if validate_job_id(&id)?.kind == "array-group" {
            return Err("作业 ID 格式不正确".into());
        }
        let raw_nodes = job["nodes"].as_u64();
        let invalid_node_count = raw_nodes.is_some_and(|n| !(1..=4096).contains(&n));
        let count = raw_nodes.filter(|n| (1..=4096).contains(n)).unwrap_or(1);
        let node_list = text(job, "nodeList");
        let nodes = job_nodes(&node_list, count);
        probes.push(JobProbe {
            id: id.clone(),
            name: text(job, "name"),
            node_count: count as usize,
            node_list,
            nodes,
            invalid_node_count,
            command: format!(
                "srun --jobid={id} --overlap -N{count} -n{count} --ntasks-per-node=1 --label /usr/bin/env nvidia-smi"
            ),
        });
    }
    Ok(probes)
}

pub struct Monitor {
    streams: Mutex<HashMap<String, resident::Session>>,
    stream_retry_at: Mutex<HashMap<String, u64>>,
    node_gpu: Mutex<Value>,
    running: Mutex<Option<(u64, Vec<Value>)>>,
    profile: Mutex<Value>,
    executor: Arc<dyn Executor>,
    events: Events,
    cancel: CancellationToken,
    started: AtomicBool,
    gpu: Mutex<Value>,
    slurm: Mutex<Value>,
    storage: Mutex<Value>,
    gpu_gate: Mutex<()>,
    // Serializes primary queries and owns the current request's optional GRES lookup.
    slurm_gate: Mutex<CancellationToken>,
    storage_gate: Mutex<()>,
    job_gate: Mutex<()>,
    storage_action_gate: Mutex<()>,
    gpu_notify: Notify,
    slurm_notify: Notify,
    storage_notify: Notify,
    gpu_probe: Mutex<CancellationToken>,
    gpu_epoch: AtomicU64,
    slurm_epoch: AtomicU64,
    job_probe_cursor: AtomicUsize,
    summary_mode: AtomicBool,
    session_all: AtomicBool,
    gpu_models: OnceCell<HashMap<String, String>>,
    initial_remaining: AtomicU32,
    tokens: Mutex<HashMap<String, Confirmation>>,
    gpu_stop_tokens: Mutex<HashMap<String, StopTicket>>,
    slurm_enabled: bool,
    storage_enabled: bool,
}
impl Monitor {
    pub fn new(mut profile: Value, executor: Arc<dyn Executor>, events: Events) -> Arc<Self> {
        // A saved personal view must not bypass this connection's node probe.
        if profile["gpu"]["scope"] == "mine" {
            profile["gpu"]["scope"] = json!("auto");
        }
        let options = normalize_gpu(&profile["gpu"]);
        let username = profile["username"].as_str().unwrap_or("");
        let slurm_enabled = std::env::var("LION_SLURM_DISABLED").ok().as_deref() != Some("1");
        Arc::new(Self {
            streams: Mutex::new(HashMap::new()),
            stream_retry_at: Mutex::new(HashMap::new()),
            node_gpu: Mutex::new(Value::Null),
            running: Mutex::new(None),
            gpu: Mutex::new(blank_gpu(&options)),
            slurm: Mutex::new(blank_slurm("mine")),
            storage: Mutex::new(blank_storage(username)),
            initial_remaining: AtomicU32::new(
                options["stableSamples"]
                    .as_u64()
                    .unwrap_or(2)
                    .saturating_sub(1) as u32,
            ),
            profile: Mutex::new(profile),
            executor,
            events,
            cancel: CancellationToken::new(),
            started: AtomicBool::new(false),
            gpu_gate: Mutex::new(()),
            slurm_gate: Mutex::new(CancellationToken::new()),
            storage_gate: Mutex::new(()),
            job_gate: Mutex::new(()),
            storage_action_gate: Mutex::new(()),
            gpu_notify: Notify::new(),
            slurm_notify: Notify::new(),
            storage_notify: Notify::new(),
            gpu_probe: Mutex::new(CancellationToken::new()),
            gpu_epoch: AtomicU64::new(0),
            slurm_epoch: AtomicU64::new(0),
            job_probe_cursor: AtomicUsize::new(0),
            summary_mode: AtomicBool::new(false),
            session_all: AtomicBool::new(false),
            gpu_models: OnceCell::new(),
            tokens: Mutex::new(HashMap::new()),
            gpu_stop_tokens: Mutex::new(HashMap::new()),
            slurm_enabled,
            storage_enabled: slurm_enabled
                && std::env::var("LION_STORAGE_DISABLED").ok().as_deref() != Some("1"),
        })
    }
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        for kind in ["gpu", "slurm", "storage"] {
            let monitor = self.clone();
            tokio::spawn(async move {
                monitor.run_loop(kind).await;
            });
        }
    }
    async fn run_loop(self: Arc<Self>, kind: &'static str) {
        match kind {
            "gpu" => self.poll_gpu(false).await,
            "slurm" => self.poll_slurm().await,
            _ => self.poll_storage().await,
        }
        loop {
            if self.cancel.is_cancelled() {
                return;
            }
            let (at, notify) = match kind {
                "gpu" => (
                    self.gpu.lock().await["nextPollAt"].as_u64(),
                    &self.gpu_notify,
                ),
                "slurm" => (
                    self.slurm.lock().await["nextPollAt"].as_u64(),
                    &self.slurm_notify,
                ),
                _ => (
                    self.storage.lock().await["nextPollAt"].as_u64(),
                    &self.storage_notify,
                ),
            };
            let delay =
                Duration::from_millis(at.map(|v| v.saturating_sub(now())).unwrap_or(86_400_000));
            tokio::select! { biased;
                _=self.cancel.cancelled()=>return,
                _=notify.notified()=>continue,
                _=tokio::time::sleep(delay)=>{}
            }
            if at.is_none() {
                continue;
            }
            match kind {
                "gpu" => self.poll_gpu(false).await,
                "slurm" => self.poll_slurm().await,
                _ => self.poll_storage().await,
            }
        }
    }
    pub async fn stop(&self) {
        self.cancel.cancel();
        self.gpu_epoch.fetch_add(1, Ordering::SeqCst);
        self.streams.lock().await.clear();
        self.slurm_epoch.fetch_add(1, Ordering::SeqCst);
        self.tokens.lock().await.clear();
    }
    fn connected(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            Err("SSH 未连接或连接已变化，请重新确认".into())
        } else {
            Ok(())
        }
    }
    fn emit(&self, kind: &str, value: &Value) {
        if !self.cancel.is_cancelled() {
            (self.events)(kind, value.clone());
        }
    }
    fn event(&self, level: &str, message: &str) {
        self.emit("event",&json!({"id":uuid::Uuid::new_v4().to_string(),"time":now(),"level":level,"message":message}));
    }
    async fn exec(&self, command: &str, storage: bool) -> Result<String, QueryError> {
        exec_with(&self.executor, &self.cancel, command, storage).await
    }
    pub async fn refresh_gpu(&self) {
        self.poll_gpu(true).await;
        self.gpu_notify.notify_one();
    }
    pub async fn refresh_slurm(self: &Arc<Self>) {
        self.poll_slurm().await;
        self.slurm_notify.notify_one();
    }
    pub async fn refresh_storage(&self) {
        self.poll_storage().await;
        self.storage_notify.notify_one();
    }
    pub async fn slurm_without_node_gpu(&self) -> bool {
        let slurm = self.slurm.lock().await["availability"] == "available";
        slurm && has_no_node_gpu(&*self.node_gpu.lock().await)
    }
    pub async fn set_gpu_scope(&self, scope: &str, options: Value) -> Result<(), String> {
        self.update_gpu_inner(options, Some(scope)).await
    }
    pub async fn update_gpu(&self, options: Value) -> Result<(), String> {
        self.update_gpu_inner(options, None).await
    }
    async fn update_gpu_inner(
        &self,
        options: Value,
        manual_scope: Option<&str>,
    ) -> Result<(), String> {
        self.connected()?;
        let mut options = normalize_gpu(&options);
        // Serialize option changes and publication, never hold this lock during I/O.
        let mut profile = self.profile.lock().await;
        let prior = normalize_gpu(&profile["gpu"]);
        if manual_scope.is_none() {
            options["scope"] = prior["scope"].clone();
        }
        let rules_changed = ["idleUtil", "idleMemoryMiB", "stableSamples"]
            .iter()
            .any(|k| prior[k] != options[k]);
        let scope_changed = prior["scope"] != options["scope"];
        let prev_all = self.session_all.load(Ordering::SeqCst);
        let next_all = match manual_scope {
            Some("all") => true,
            Some("mine") => false,
            _ => prev_all,
        };
        let manual_changed = prev_all != next_all;
        self.session_all.store(next_all, Ordering::SeqCst);
        let effective_scope_changed = scope_changed || manual_changed;
        profile["gpu"] = options.clone();
        if manual_scope == Some("mine")
            && !rules_changed
            && prior["enabled"] == options["enabled"]
            && prior["intervalSec"] == options["intervalSec"]
        {
            let mut state = self.gpu.lock().await;
            if state["effectiveScope"] == "all"
                && state["lastUpdated"].is_u64()
                && state["cards"]
                    .as_array()
                    .is_some_and(|cards| !cards.is_empty())
            {
                let slurm = self.slurm.lock().await["availability"] == "available";
                self.project_personal(&mut state, &profile, slurm).await;
                self.emit("gpu", &state);
                // Leave the scheduler, stability counters and any already-running
                // node probe alone. Publication also checks the live scope.
                return Ok(());
            }
        }
        self.gpu_epoch.fetch_add(1, Ordering::SeqCst);
        self.gpu_probe.lock().await.cancel();
        self.streams.lock().await.clear();
        self.initial_remaining.store(0, Ordering::SeqCst);
        let mut cache = self.node_gpu.lock().await;
        let mut state = self.gpu.lock().await;
        if options["enabled"] == false && manual_scope.is_none() {
            if rules_changed {
                *cache = Value::Null;
            }
            state["intervalSec"] = options["intervalSec"].clone();
            state["nextPollAt"] = Value::Null;
            state["initialConfirming"] = json!(false);
            if matches!(
                state["status"].as_str(),
                Some("loading" | "polling" | "checking")
            ) {
                state["status"] = json!(if state["lastUpdated"].is_null() {
                    "paused"
                } else {
                    "ready"
                });
            }
            self.emit("gpu", &state);
            self.gpu_notify.notify_one();
            return Ok(());
        }
        if rules_changed {
            *cache = Value::Null;
        }
        let slurm = self.slurm.lock().await["availability"] == "available";
        let mode = gpu_scope(&options, slurm, &cache, next_all);
        if !rules_changed
            && !effective_scope_changed
            && state["scopeMode"] == mode
            && state["availability"] == "available"
        {
            state["intervalSec"] = options["intervalSec"].clone();
            if state["status"] != "ready" {
                state["status"] = json!("loading");
            }
            state["nextPollAt"] = json!(now());
            self.emit("gpu", &state);
            self.gpu_notify.notify_one();
            return Ok(());
        }
        let mut next = if mode != "slurm-job" && !cache.is_null() {
            cache.clone()
        } else {
            blank_gpu(&options)
        };
        scope_state(&mut next, &options, mode, &text(&profile, "username"));
        if manual_scope.is_some() {
            if slurm && mode == "node" && has_no_node_gpu(&cache) {
                next["availability"] = json!("available");
                next["lastUpdated"] = cache["availabilityCheckedAt"].clone();
            }
            next["error"] = Value::Null;
            next["initialConfirming"] = json!(false);
        }
        if manual_scope.is_some() || next["status"] != "ready" {
            next["status"] = json!("loading");
        }
        next["nextPollAt"] = json!(now());
        *state = next;
        self.emit("gpu", &state);
        self.gpu_notify.notify_one();
        Ok(())
    }
    async fn project_personal(&self, state: &mut Value, profile: &Value, slurm: bool) {
        state["nodeProjection"] = json!(true);
        let mode = if slurm { "slurm-job" } else { "user-process" };
        scope_state(state, &profile["gpu"], mode, &text(profile, "username"));
        if slurm {
            let running = self.running.lock().await;
            let jobs = running
                .as_ref()
                .filter(|(at, _)| now().saturating_sub(*at) < SLURM_INTERVAL_SEC * 1000)
                .map(|(_, jobs)| jobs.as_slice())
                .unwrap_or_default();
            cached_job_view(state, jobs, &text(profile, "host"));
        }
    }
    pub async fn set_slurm_scope(self: &Arc<Self>, scope: &str) -> Result<(), String> {
        self.initialize_slurm_scope(scope).await?;
        self.refresh_slurm().await;
        Ok(())
    }
    /// Set the initial scope before starting the independent query task. This
    /// never waits for a remote command, so disconnect remains responsive.
    pub async fn initialize_slurm_scope(&self, scope: &str) -> Result<(), String> {
        self.connected()?;
        if !self.slurm_enabled {
            return Err("当前连接已禁用 Slurm 作业查询".into());
        }
        if !["mine", "all"].contains(&scope) {
            return Err("作业范围应为个人或全部".into());
        }
        {
            let mut state = self.slurm.lock().await;
            if state["scope"] != scope {
                self.slurm_epoch.fetch_add(1, Ordering::SeqCst);
                let available = state["availability"] == "available";
                *state = blank_slurm(scope);
                // A different queue scope does not invalidate the known Slurm
                // capability. Keep the card mounted while replacing its rows.
                if available {
                    state["availability"] = json!("available");
                }
                state["status"] = json!("loading");
                self.emit("slurm", &state);
                self.tokens
                    .lock()
                    .await
                    .retain(|_, v| v.purpose != "cancel");
            }
        }
        Ok(())
    }
    async fn running_jobs(&self, user: &str) -> Result<Vec<Value>, String> {
        // The queue worker already polls all our running jobs. Never add
        // another controller RPC per GPU tick or keep a failed snapshot alive.
        if self.executor.supports_streams() {
            let cache = self.running.lock().await;
            if let Some((at, jobs)) = cache.as_ref() {
                if now().saturating_sub(*at) < 90_000 {
                    return Ok(jobs.clone());
                }
            }
            drop(cache);
            self.streams.lock().await.clear();
            let queue = self.slurm.lock().await;
            return Err(queue["error"]
                .as_str()
                .unwrap_or("监测服务尚未就绪，请稍后重试")
                .to_owned());
        }
        let snapshot = self.running.lock().await.clone();
        if let Some((time, jobs)) = &snapshot {
            if now().saturating_sub(*time) < 15000 {
                return Ok(jobs.clone());
            }
        }
        let command = format!(
            "{} -t R -o '%i|%j|%D|%N'",
            slurm_queue_command("squeue -h", user, "mine")?
        );
        let raw = self.exec(&command, false).await.map_err(|e| e.message)?;
        let mut jobs = vec![];
        for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let err = "Slurm 作业信息格式不正确";
            let (id, tail) = line.split_once('|').ok_or(err)?;
            let (tail, list) = tail.rsplit_once('|').ok_or(err)?;
            let (name, n) = tail.rsplit_once('|').ok_or(err)?;
            jobs.push(json!({"id":id,"name":name,"nodes":n.parse::<u64>().map_err(|_|err)?,"nodeList":list}));
        }
        let mut cache = self.running.lock().await;
        if *cache != snapshot {
            if let Some((_, latest)) = &*cache {
                return Ok(latest.clone());
            }
        }
        *cache = Some((now(), jobs.clone()));
        Ok(jobs)
    }
    async fn job_summary(
        &self,
        user: &str,
        options: &Value,
        previous: &Value,
        epoch: u64,
    ) -> Result<Value, String> {
        self.job_summary_until(
            user,
            options,
            previous,
            epoch,
            tokio::time::Instant::now() + Duration::from_secs(JOB_PROBE_DEADLINE_SEC.max(60)),
        )
        .await
    }
    async fn job_summary_until(
        &self,
        user: &str,
        options: &Value,
        previous: &Value,
        epoch: u64,
        deadline: tokio::time::Instant,
    ) -> Result<Value, String> {
        let jobs = self.running_jobs(user).await?;
        if jobs.is_empty() || jobs.len() > resident::LIMIT {
            self.streams.lock().await.clear();
        }
        let mut collected: Vec<(usize, Vec<Value>, Vec<Value>)> = vec![];
        let mut error = None;
        let mut completed = 0;
        let start = if jobs.is_empty() {
            0
        } else {
            self.job_probe_cursor.load(Ordering::Relaxed) % jobs.len()
        };
        let mut batch: Vec<(usize, JobProbe)> = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut probe_order = Vec::with_capacity(jobs.len());
        for (orig_index, job) in jobs.iter().enumerate() {
            let probes = job_probes(std::slice::from_ref(job))?;
            if !seen_ids.insert(text(job, "id")) {
                return Err("Slurm 作业信息格式不正确".into());
            }
            probe_order.push((orig_index, probes));
        }
        for (orig_index, probes) in probe_order[start..].iter().chain(&probe_order[..start]) {
            for (node_index, probe) in probes.iter().enumerate() {
                batch.push((orig_index * 1024 + node_index, probe.clone()));
            }
        }

        let mut timed_out = false;
        if batch.is_empty() {
            // No running jobs to probe.
        } else if tokio::time::Instant::now() >= deadline {
            timed_out = true;
        } else if options["enabled"] == true
            && self.executor.supports_streams()
            && batch.len() <= resident::LIMIT
            && self.use_streams(&batch).await
        {
            let interval = options["intervalSec"].as_u64().unwrap_or(5);
            for (order, sample) in self
                .stream_samples(batch, user, interval, epoch, deadline)
                .await?
            {
                match sample {
                    Ok((rows, processes, incomplete)) => {
                        collected.push((order, rows, processes));
                        completed += usize::from(!incomplete);
                    }
                    Err(message) => error = Some(message),
                }
            }
        } else if batch.len() == 1 {
            if epoch != self.gpu_epoch.load(Ordering::SeqCst) {
                return Err("连接已关闭".into());
            }
            let (order_key, probe) = batch.into_iter().next().unwrap();
            let result = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err("SSH 连接已断开".into()),
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    None
                }
                res = probe_one(self.executor.clone(), self.cancel.clone(), probe, user.to_owned()) => Some(res),
            };
            if epoch != self.gpu_epoch.load(Ordering::SeqCst) {
                return Err("连接已关闭".into());
            }
            if let Some((_probe, parsed)) = result {
                match parsed {
                    Ok((r, p, incomplete)) => {
                        collected.push((order_key, r, p));
                        if !incomplete {
                            completed += 1;
                        }
                    }
                    Err(e) => error = Some(e),
                }
            }
        } else {
            if epoch != self.gpu_epoch.load(Ordering::SeqCst) {
                return Err("连接已关闭".into());
            }
            let probes_only: Vec<JobProbe> = batch.iter().map(|(_, p)| p.clone()).collect();
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            let script =
                build_job_batch_command(&probes_only, &nonce, JOB_BATCH_PER_JOB_TIMEOUT_SEC)?;
            let waves = (probes_only.len().div_ceil(JOB_BATCH_CONCURRENCY)).max(1) as u64;
            let batch_timeout = Duration::from_secs(
                (waves * JOB_BATCH_PER_JOB_TIMEOUT_SEC + 10)
                    .min(JOB_PROBE_DEADLINE_SEC.max(60)),
            );
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let exec_timeout = batch_timeout.min(remaining);
            let exec_result = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err("SSH 连接已断开".into()),
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    None
                }
                res = self.executor.exec(&script, exec_timeout, MAX_OUTPUT) => Some(res),
            };
            if epoch != self.gpu_epoch.load(Ordering::SeqCst) {
                return Err("连接已关闭".into());
            }
            match exec_result {
                None => {}
                Some(Err(e)) => {
                    if e.contains("超时") {
                        timed_out = true;
                    }
                    error = Some(e);
                }
                Some(Ok(output)) => {
                    let parsed_batch = parse_job_batch_output(&output.stdout, &nonce, batch.len());
                    if parsed_batch.iter().all(Option::is_none) && output.exit_code != Some(0) {
                        let message = if output.stderr.trim().is_empty() {
                            format!(
                                "查询失败（退出码 {}）",
                                output
                                    .exit_code
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "未知".into())
                            )
                        } else {
                            limited(output.stderr.trim())
                        };
                        error = Some(message);
                    } else {
                        for ((order_key, probe), entry) in
                            batch.into_iter().zip(parsed_batch.into_iter())
                        {
                            match interpret_batch_job_output(&probe, user, entry) {
                                Ok((r, p, incomplete)) => {
                                    collected.push((order_key, r, p));
                                    if !incomplete {
                                        completed += 1;
                                    }
                                }
                                Err(e) => {
                                    if error.is_none() {
                                        error = Some(e);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !jobs.is_empty() {
            if timed_out || completed < jobs.len() {
                self.job_probe_cursor
                    .store((start + completed.max(1)) % jobs.len(), Ordering::Relaxed);
            } else {
                self.job_probe_cursor.store(0, Ordering::Relaxed);
            }
        }
        collected.sort_by_key(|(order_key, _, _)| *order_key);
        let mut rows = vec![];
        let mut processes = vec![];
        for (_, r, p) in collected {
            rows.extend(r);
            processes.extend(p);
        }
        let partial = completed != jobs.len();
        if error.is_some() && !self.executor.supports_streams() {
            self.running.lock().await.take();
        }
        if timed_out && error.is_none() {
            error = Some("远程指令执行超时".into());
        }
        let mut summary = summarize_gpu(
            &rows,
            &processes,
            options,
            previous["cards"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
        );
        let status = if partial {
            "error"
        } else if jobs.is_empty() {
            "no-running-jobs"
        } else if rows.is_empty() {
            "no-job-gpus"
        } else {
            "ready"
        };
        merge(
            &mut summary,
            json!({"jobGpuStatus":status,"jobCount":jobs.len(),"totalJobCount":jobs.len(),"probedJobCount":completed,"partial":partial,"error":error,"status":if error.is_some()&&rows.is_empty(){"error"}else{"ready"}}),
        );
        Ok(summary)
    }
    async fn poll_jobs(&self, options: &Value, user: &str, epoch: u64) {
        let publication = self.profile.lock().await;
        if epoch != self.gpu_epoch.load(Ordering::SeqCst) {
            return;
        }
        let previous = self.gpu.lock().await.clone();
        if previous["autoSwitchedToMine"] != true && options["scope"] != "mine" {
            self.event("info", "登录节点没有显卡，已自动切换到个人作业显卡")
        }
        let mut state = blank_gpu(options);
        scope_state(&mut state, options, "slurm-job", user);
        merge(
            &mut state,
            json!({"availability":"available","availabilityCheckedAt":now(),"status":"loading"}),
        );
        if previous["scopeMode"] != "slurm-job" {
            *self.gpu.lock().await = state.clone();
            self.emit("gpu", &state)
        }
        drop(publication);
        match self.job_summary(user, options, &previous, epoch).await {
            Ok(summary) => merge(&mut state, summary),
            Err(e) => merge(
                &mut state,
                json!({"jobGpuStatus":"error","status":"error","error":e}),
            ),
        }
        if state["status"] == "error" {
            // A failed probe is not an empty sample. Only reuse real data
            // from the same scope, never the login node's previous cards.
            if previous["scopeMode"] == "slurm-job"
                && previous["lastUpdated"].is_u64()
                && previous["total"].as_u64().is_some_and(|n| n > 0)
            {
                for field in ["lastUpdated", "cards", "idleCount", "total"] {
                    state[field] = previous[field].clone();
                }
            }
        } else {
            state["lastUpdated"] = json!(now());
        }
        if options["enabled"] == true {
            state["nextPollAt"] = json!(now() + options["intervalSec"].as_u64().unwrap() * 1000)
        }
        let _publication = self.profile.lock().await;
        let mut current = self.gpu.lock().await;
        if self.cancel.is_cancelled() || epoch != self.gpu_epoch.load(Ordering::SeqCst) {
            return;
        }
        *current = state;
        self.emit("gpu", &current);
    }

    async fn poll_gpu(&self, force: bool) {
        let _gate = self.gpu_gate.lock().await;
        let profile = self.profile.lock().await;
        let options = normalize_gpu(&profile["gpu"]);
        let token = self.cancel.child_token();
        *self.gpu_probe.lock().await = token.clone();
        if self.connected().is_err()
            || (!force
                && options["enabled"] == false
                && self.gpu.lock().await["nextPollAt"].is_null())
        {
            return;
        }
        let epoch = self.gpu_epoch.load(Ordering::SeqCst);
        {
            let mut state = self.gpu.lock().await;
            state["status"] = json!("loading");
            if state["scopeMode"] == "slurm-job" {
                state["nodeProjection"] = json!(false);
            }
            state["nextPollAt"] = Value::Null;
            self.emit("gpu", &state);
        }
        let user = text(&profile, "username");
        drop(profile);
        tokio::select! {biased; _=token.cancelled()=>{},_=self.sample_gpu(options,user,epoch)=>{}}
    }
    async fn sample_gpu(&self, options: Value, user: String, epoch: u64) {
        let mut state = self.node_gpu.lock().await.clone();
        let slurm = self.slurm.lock().await["availability"] == "available";
        if gpu_scope(
            &options,
            slurm,
            &state,
            self.session_all.load(Ordering::SeqCst),
        ) == "slurm-job"
        {
            self.poll_jobs(&options, &user, epoch).await;
            return;
        }
        if state.is_null() {
            state = blank_gpu(&options)
        }
        let mut result = self.read_gpu().await;
        let mut process_error = None;
        if let Ok((_, processes)) = &mut result {
            let pids = processes
                .iter()
                .filter_map(|p| gpu_process::pid(&p["pid"]).ok())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            if !pids.is_empty() {
                let details = match gpu_process::query(&pids) {
                    Ok(command) => self
                        .exec(&command, false)
                        .await
                        .map_err(|e| e.message)
                        .and_then(|output| gpu_process::parse(&output, &pids)),
                    Err(error) => Err(error),
                };
                match details {
                    Ok(details) => {
                        for process in processes {
                            if let Some(fields) = gpu_process::pid(&process["pid"])
                                .ok()
                                .and_then(|pid| details.get(&pid))
                            {
                                merge(process, fields.clone());
                            }
                        }
                    }
                    Err(_) => process_error = Some("无法读取 GPU 进程归属，暂不能结束进程"),
                }
            }
        }
        if self.cancel.is_cancelled() || epoch != self.gpu_epoch.load(Ordering::SeqCst) {
            return;
        }
        match result {
            Ok((rows, processes)) => {
                let summary = summarize_gpu(
                    &rows,
                    &processes,
                    &options,
                    state["cards"].as_array().map(Vec::as_slice).unwrap_or(&[]),
                );
                let initial = self.initial_remaining.load(Ordering::SeqCst) > 0
                    && summary["cards"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v["idleCandidate"] == true && v["idle"] == false);
                state = summary;
                merge(
                    &mut state,
                    json!({"status":"ready","lastUpdated":now(),"nextPollAt":null,"intervalSec":options["intervalSec"],
                  "queryMode":if self.summary_mode.load(Ordering::SeqCst){"summary"}else{"csv"},"error":null,"processError":process_error,"availability":"available","availabilityReason":null,"availabilityCheckedAt":now(),"initialConfirming":initial}),
                );
            }
            Err(error) => {
                self.initial_remaining.store(0, Ordering::SeqCst);
                let availability = gpu_availability(&error);
                if availability != "unknown" || state["availability"] != "available" {
                    state["availability"] = json!(availability);
                }
                merge(
                    &mut state,
                    json!({"status":"error","error":limited(&error.message),"initialConfirming":false,"availabilityReason":gpu_reason(&error,availability),"availabilityCheckedAt":now()}),
                );
                if let Some(mut rows) = error.gpu_rows {
                    if state["availability"] == "available" {
                        for row in &mut rows {
                            row["processesKnown"] = json!(false);
                        }
                        merge(&mut state, summarize_gpu(&rows, &[], &options, &[]));
                    }
                }
                if ["absent", "unavailable"]
                    .iter()
                    .any(|v| state["availability"] == *v)
                {
                    merge(
                        &mut state,
                        json!({"cards":[],"idleCount":0,"total":0,"lastUpdated":null}),
                    );
                }
                if let Some(cards) = state["cards"].as_array_mut() {
                    for card in cards {
                        card["stableCount"] = json!(0);
                    }
                }
            }
        }
        if options["enabled"] == true {
            let interval = if state["initialConfirming"] == true
                && self.initial_remaining.load(Ordering::SeqCst) > 0
            {
                self.initial_remaining.fetch_sub(1, Ordering::SeqCst);
                250
            } else {
                self.initial_remaining.store(0, Ordering::SeqCst);
                state["initialConfirming"] = json!(false);
                if ["absent", "unavailable"]
                    .iter()
                    .any(|v| state["availability"] == *v)
                {
                    60_000
                } else {
                    options["intervalSec"].as_u64().unwrap_or(5) * 1000
                }
            };
            state["nextPollAt"] = json!(now() + interval);
        } else {
            state["nextPollAt"] = Value::Null;
        }
        let publication = self.profile.lock().await;
        if self.cancel.is_cancelled() || epoch != self.gpu_epoch.load(Ordering::SeqCst) {
            return;
        }
        *self.node_gpu.lock().await = state.clone();
        let slurm_available = self.slurm.lock().await["availability"] == "available";
        // A cached switch may have happened while this node query was in flight.
        let switched = publication["gpu"]["scope"] == "mine" && options["scope"] != "mine";
        if !switched
            && options["scope"] != "mine"
            && state["status"] == "ready"
            && state["total"] != 0
        {
            self.session_all.store(true, Ordering::SeqCst);
        }
        let mode = gpu_scope(
            &options,
            slurm_available,
            &state,
            self.session_all.load(Ordering::SeqCst),
        );
        if mode == "slurm-job" && !switched {
            drop(publication);
            self.poll_jobs(&options, &user, epoch).await;
            return;
        }
        if slurm_available
            && matches!(
                state["availability"].as_str(),
                Some("absent" | "unavailable")
            )
        {
            // Keep the raw capability in node_gpu, but present an empty sample
            // on a login node at the configured interval, not the 60s backoff.
            let sampled = now();
            let next = (options["enabled"] == true)
                .then(|| sampled + options["intervalSec"].as_u64().unwrap_or(5) * 1000);
            merge(
                &mut state,
                json!({"status":"ready","availability":"available",
                "availabilityReason":null,"error":null,"processError":null,
                "lastUpdated":sampled,"nextPollAt":next}),
            );
        }
        if switched {
            self.project_personal(&mut state, &publication, slurm_available)
                .await;
        } else {
            scope_state(&mut state, &options, mode, &user);
        }
        let mut current = self.gpu.lock().await;
        if self.cancel.is_cancelled() || epoch != self.gpu_epoch.load(Ordering::SeqCst) {
            return;
        }
        *current = state;
        self.emit("gpu", &current);
    }
    async fn read_summary(&self) -> Result<(Vec<Value>, Vec<Value>), QueryError> {
        let output = self.exec(SUMMARY_QUERY, false).await?;
        let (mut rows, processes, complete) = parse_summary(&output).map_err(QueryError::new)?;
        let models = if self.summary_mode.load(Ordering::SeqCst)
            && rows.iter().any(|row| row.get("pciBusId").is_some())
        {
            Some(
                self.gpu_models.get_or_init(|| async {
                    self.exec(GPU_MODELS_QUERY, false)
                        .await
                        .map(|output| parse_gpu_models(&output))
                        .unwrap_or_default()
                }).await,
            )
        } else {
            None
        };
        for row in &mut rows {
            let bus = row.as_object_mut().unwrap().remove("pciBusId");
            if let Some(name) = models.and_then(|models| models.get(bus.as_ref()?.as_str()?)) {
                row["name"] = json!(name);
            }
        }
        if !complete {
            let mut e = QueryError::new("nvidia-smi 进程表不完整，无法确认显卡是否空闲");
            e.detected = true;
            e.gpu_rows = Some(rows);
            return Err(e);
        }
        Ok((rows, processes))
    }
    async fn read_gpu(&self) -> Result<(Vec<Value>, Vec<Value>), QueryError> {
        if self.summary_mode.load(Ordering::SeqCst) {
            return self.read_summary().await;
        }
        let mut known_rows = None;
        let csv_result = async {
            let rows =
                parse_gpu_rows(&self.exec(GPU_QUERY, false).await?).map_err(QueryError::new)?;
            known_rows = Some(rows.clone());
            // The summary includes graphics processes too. Keep CSV UUIDs and
            // precise GPU metrics, and map the full process table by GPU index.
            let processes = match self.read_summary().await {
                Ok((summary_rows, mut processes)) => {
                    for process in &mut processes {
                        if let Some(card) = summary_rows
                            .iter()
                            .find(|card| card["uuid"] == process["uuid"])
                            .and_then(|summary| {
                                rows.iter().find(|card| card["index"] == summary["index"])
                            })
                        {
                            process["uuid"] = card["uuid"].clone();
                        }
                    }
                    processes
                }
                Err(_) => parse_compute_rows(&self.exec(COMPUTE_QUERY, false).await?).map_err(QueryError::new)?,
            };
            Ok((rows, processes))
        }
        .await;
        match csv_result {
            Ok(value) => Ok(value),
            Err(error) => {
                let capability = gpu_availability(&error);
                if self.cancel.is_cancelled()
                    || capability == "absent"
                    || (capability == "unavailable" && known_rows.is_none())
                {
                    return Err(error);
                }
                self.summary_mode.store(true, Ordering::SeqCst);
                match self.read_summary().await {
                    Ok(value) => {
                        self.event("info", "服务器仅支持状态输出，已使用兼容模式");
                        Ok(value)
                    }
                    Err(mut error) => {
                        if known_rows.is_some() && gpu_availability(&error) == "unknown" {
                            error.detected = true;
                            if error.gpu_rows.is_none() {
                                error.gpu_rows = known_rows;
                            }
                        }
                        Err(error)
                    }
                }
            }
        }
    }
    // Stop a departed allocation as soon as the primary queue response arrives.
    // Optional GRES metadata can take another complete scheduler timeout.
    async fn reconcile_streams(
        &self,
        result: &Result<Vec<Value>, QueryError>,
        user: &str,
        epoch: u64,
    ) {
        let profile = self.profile.lock().await;
        let queue = self.slurm.lock().await;
        if self.cancel.is_cancelled() || epoch != self.slurm_epoch.load(Ordering::SeqCst) {
            return;
        }
        let own = result
            .as_ref()
            .ok()
            .map(|jobs| running_for_user(jobs, user));
        let mut cache = self.running.lock().await;
        let previous = cache.take();
        let departed: HashSet<String> = previous
            .iter()
            .flat_map(|(_, old)| old.iter())
            .filter(|j| {
                !own.as_ref().is_some_and(|jobs| {
                    jobs.iter().any(|v| {
                        j["id"] == v["id"]
                            && j["nodeList"] == v["nodeList"]
                            && j["nodes"] == v["nodes"]
                    })
                })
            })
            .map(|j| text(j, "id"))
            .collect();
        let removed = !departed.is_empty();
        let recovered = previous.is_none() && own.is_some();
        let changed = removed
            || recovered
            || previous.as_ref().map(|(_, v)| v.len()) != own.as_ref().map(Vec::len);
        *cache = own.map(|jobs| (now(), jobs));
        drop(cache);
        drop(queue);
        self.stream_retry_at
            .lock()
            .await
            .retain(|id, _| !departed.contains(id));
        let mut current = self.gpu.lock().await;
        if current["scopeMode"] != "slurm-job" || current["nodeProjection"] == true {
            return;
        }
        if result.is_err() || removed || recovered {
            self.gpu_epoch.fetch_add(1, Ordering::SeqCst);
            self.gpu_probe.lock().await.cancel();
            self.streams
                .lock()
                .await
                .retain(|id, _| result.is_ok() && !departed.contains(id));
            if result.is_ok() {
                // Never carry stale cards across a change of allocation.
                if let Some(cards) = current["cards"].as_array_mut() {
                    cards.retain(|c| !recovered && !departed.contains(&text(c, "jobId")));
                    let idle = cards.iter().filter(|c| c["idle"] == true).count();
                    let total = cards.len();
                    current["idleCount"] = json!(idle);
                    current["total"] = json!(total);
                    if total == 0 {
                        current["lastUpdated"] = Value::Null;
                    }
                }
            }
            if profile["gpu"]["enabled"] == false {
                current["status"] = json!("paused");
                current["nextPollAt"] = Value::Null;
                self.emit("gpu", &current);
            }
        }
        if profile["gpu"]["enabled"] != false && (changed || result.is_err()) {
            current["nextPollAt"] = json!(now());
            self.gpu_notify.notify_one();
        }
    }
    fn emit_slurm(&self, state: &Value, jobs_changed: bool) {
        if jobs_changed {
            self.emit("slurm", state);
        } else {
            let metadata = state.as_object().unwrap().iter()
                .filter(|(key, _)| key.as_str() != "jobs")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            self.emit("slurm-meta", &Value::Object(metadata));
        }
    }
    async fn poll_slurm(self: &Arc<Self>) {
        let mut request = self.slurm_gate.lock().await;
        if self.connected().is_err() || !self.slurm_enabled {
            return;
        }
        let epoch;
        let scope;
        {
            let mut state = self.slurm.lock().await;
            request.cancel();
            *request = self.cancel.child_token();
            epoch = self.slurm_epoch.load(Ordering::SeqCst);
            scope = text(&state, "scope");
            // A fresh monitor must clear any rows retained across a reconnect.
            let initial = state["status"] == "unknown";
            state["status"] = json!("loading");
            state["nextPollAt"] = Value::Null;
            self.emit_slurm(&state, initial);
        }
        let username = text(&*self.profile.lock().await, "username");
        let command = squeue_command(&username, &scope);
        let mut query_succeeded = false;
        let result = match command {
            Ok(command) => match self.exec(&command, false).await {
                Ok(output) => {
                    query_succeeded = true;
                    parse_squeue(&output).map_err(QueryError::new)
                }
                Err(e) => Err(e),
            },
            Err(e) => Err(QueryError::new(e)),
        };
        let queue_checked_at = now();
        if self.executor.supports_streams() {
            self.reconcile_streams(&result, &username, epoch).await;
        }
        let mut state = self.slurm.lock().await;
        // The scope may change while this response waits for the state lock.
        if self.cancel.is_cancelled() || epoch != self.slurm_epoch.load(Ordering::SeqCst) {
            return;
        }
        let mut jobs_changed = false;
        let mut enrich = false;
        match result {
            Ok(jobs) => {
                let first = state["availability"] != "available";
                enrich = jobs.iter().any(has_slurm_allocation);
                clear_slurm_gpu_indices(&mut state);
                jobs_changed = state["jobs"].as_array() != Some(&jobs);
                if jobs_changed {
                    state["jobs"] = Value::Array(jobs);
                }
                merge(
                    &mut state,
                    json!({"availability":"available","status":"ready","lastUpdated":queue_checked_at,"error":null,"availabilityReason":null}),
                );
                if first {
                    self.event("info", "Slurm 作业查询已启用");
                }
            }
            Err(error) => {
                let availability = if query_succeeded {
                    "available"
                } else {
                    slurm_availability(&error)
                };
                if availability != "unknown" || state["availability"] != "available" {
                    state["availability"] = json!(availability);
                }
                let message = if availability == "unavailable" {
                    "未找到 squeue，Slurm 作业监测不可用".to_string()
                } else {
                    limited(&error.message)
                };
                merge(
                    &mut state,
                    json!({"status":"error","error":message,"availabilityReason":message}),
                );
                if state["availability"] == "unavailable" {
                    jobs_changed = state["jobs"].as_array().is_some_and(|jobs| !jobs.is_empty());
                    state["jobs"] = json!([]);
                    state["lastUpdated"] = Value::Null;
                }
            }
        }
        state["nextPollAt"] = json!(
            now()
                + if state["availability"] == "unavailable" {
                    60_000
                } else {
                    SLURM_INTERVAL_SEC * 1000
                }
        );
        self.emit_slurm(&state, jobs_changed);
        let available = state["availability"] == "available";
        let own = running_for_user(state["jobs"].as_array().unwrap(), &username);
        let ready = state["status"] == "ready";
        drop(state);
        let profile = self.profile.lock().await;
        if self.cancel.is_cancelled() || epoch != self.slurm_epoch.load(Ordering::SeqCst) {
            return;
        }
        let mut finished = false;
        if ready {
            let mut cache = self.running.lock().await;
            finished = cache.as_ref().is_some_and(|(_, old)| {
                old.iter().any(|j| !own.iter().any(|v| j["id"] == v["id"]))
            });
            // GRES enrichment does not reconfirm that a job is still running.
            *cache = if finished {
                None
            } else {
                Some((queue_checked_at, own))
            };
        }
        let options = normalize_gpu(&profile["gpu"]);
        let node = self.node_gpu.lock().await;
        let mode = gpu_scope(
            &options,
            available,
            &node,
            self.session_all.load(Ordering::SeqCst),
        );
        let mut current = self.gpu.lock().await;
        if current["nodeProjection"] == true && mode == "slurm-job" {
            // A queue refresh can invalidate a job, but it must not advance
            // the next GPU sample while showing a projection of the node.
            if ready && current["status"] == "ready" && node["status"] == "ready" {
                let mut view = node.clone();
                view["nextPollAt"] = current["nextPollAt"].clone();
                view["initialConfirming"] = current["initialConfirming"].clone();
                self.project_personal(&mut view, &profile, true).await;
                *current = view;
                self.emit("gpu", &current);
            }
        } else if options["enabled"] == true {
            if (current["scopeMode"] != mode || finished && mode == "slurm-job")
                && current["status"] != "unknown"
                && current["status"] != "loading"
            {
                current["nextPollAt"] = json!(now());
                self.gpu_notify.notify_one();
            }
        } else if mode == "slurm-job" && current["scopeMode"] != "slurm-job" {
            let mut next = blank_gpu(&options);
            scope_state(&mut next, &options, mode, &username);
            merge(
                &mut next,
                json!({
                    "availability": "available",
                    "availabilityCheckedAt": now(),
                    "status": "paused",
                    "nextPollAt": null
                }),
            );
            *current = next;
            self.emit("gpu", &current);
        }
        if enrich {
            let monitor = self.clone();
            let token = request.clone();
            tokio::spawn(async move {
                monitor.enrich_slurm(&username, &scope, epoch, queue_checked_at, token).await;
            });
        }
    }
    async fn enrich_slurm(
        &self, user: &str, scope: &str, epoch: u64, checked_at: u64, request: CancellationToken,
    ) {
        let Ok(command) = slurm_queue_command(SQUEUE_GPU_COMMAND, user, scope) else { return };
        let Ok(output) = exec_with(&self.executor, &request, &command, false).await else { return };
        let Ok(data) = serde_json::from_str::<Value>(&output) else { return };
        let profile = self.profile.lock().await;
        let mut state = self.slurm.lock().await;
        // Replacement and cancellation for a same-scope refresh occur under this lock.
        if request.is_cancelled() || epoch != self.slurm_epoch.load(Ordering::SeqCst)
            || state["scope"] != scope || state["status"] != "ready"
        {
            return;
        }
        let jobs = state["jobs"].as_array_mut().unwrap();
        let updates = apply_slurm_gpu_indices(&data, jobs);
        if updates.is_empty() {
            return;
        }
        self.emit("slurm-indices", &json!({"scope":scope,"updates":updates}));
        let mut running = self.running.lock().await;
        let Some((at, cached)) = running.as_mut() else { return };
        // Never revive a cleared cache or advance the primary sample's lifetime.
        if *at != checked_at {
            return;
        }
        *cached = running_for_user(jobs, user);
        drop(running);
        drop(state);
        let node = self.node_gpu.lock().await;
        let mut current = self.gpu.lock().await;
        if current["nodeProjection"] == true && current["scopeMode"] == "slurm-job"
            && current["status"] == "ready" && node["status"] == "ready"
            && !request.is_cancelled() && epoch == self.slurm_epoch.load(Ordering::SeqCst)
        {
            let mut view = node.clone();
            view["nextPollAt"] = current["nextPollAt"].clone();
            view["initialConfirming"] = current["initialConfirming"].clone();
            self.project_personal(&mut view, &profile, true).await;
            *current = view;
            self.emit("gpu", &current);
        }
    }
    async fn poll_storage(&self) {
        let _gate = self.storage_gate.lock().await;
        if self.connected().is_err() || !self.storage_enabled {
            return;
        }
        {
            let mut state = self.storage.lock().await;
            merge(&mut state, json!({"status":"loading","nextPollAt":null}));
            self.emit("storage", &state);
        }
        let _action_gate = self.storage_action_gate.lock().await;
        let username = text(&*self.profile.lock().await, "username");
        let result = match build_storage_scan(&username) {
            Ok(command) => self
                .exec(&command, true)
                .await
                .map_err(|e| e.message)
                .and_then(|output| parse_storage_scan(&output, &username)),
            Err(e) => Err(e),
        };
        if self.cancel.is_cancelled() {
            return;
        }
        let mut state = self.storage.lock().await;
        match result {
            Ok(result) => {
                merge(&mut state, result);
                merge(
                    &mut state,
                    json!({"status":"ready","error":null,"lastUpdated":now()}),
                );
            }
            Err(error) => merge(
                &mut state,
                json!({"status":"error","error":limited(&error)}),
            ),
        }
        state["nextPollAt"] = json!(now() + 300_000);
        self.emit("storage", &state);
    }
    async fn check_job(&self, job_id: &str, epoch: u64) -> Result<Value, String> {
        self.connected()?;
        if !self.slurm_enabled {
            return Err("SSH 未连接或 Slurm 操作已禁用".into());
        }
        if epoch != self.slurm_epoch.load(Ordering::SeqCst) {
            return Err("连接已变化，请刷新作业列表后重试".into());
        }
        let state = self.slurm.lock().await;
        if state["availability"] != "available"
            || !state["error"].is_null()
            || state["lastUpdated"]
                .as_u64()
                .map(|v| now().saturating_sub(v) > 90_000)
                .unwrap_or(true)
        {
            return Err("作业列表已过期，请先刷新".into());
        }
        let rows = state["jobs"]
            .as_array()
            .ok_or("请从当前服务器的最新作业列表中选择作业")?
            .iter()
            .filter(|row| row["id"] == job_id)
            .collect::<Vec<_>>();
        if rows.len() != 1 || rows[0]["cluster"].as_str().is_some_and(|v| !v.is_empty()) {
            return Err("请从当前服务器的最新作业列表中选择作业".into());
        }
        Ok(rows[0].clone())
    }
    async fn token(&self, confirmation: Confirmation, max: usize) -> String {
        let mut tokens = self.tokens.lock().await;
        tokens.retain(|_, v| v.expires > now());
        if tokens.len() >= max {
            if let Some(key) = tokens
                .iter()
                .min_by_key(|(_, v)| v.expires)
                .map(|(k, _)| k.clone())
            {
                tokens.remove(&key);
            }
        }
        let token = uuid::Uuid::new_v4().to_string();
        tokens.insert(token.clone(), confirmation);
        token
    }
    pub async fn action(self: &Arc<Self>, method: &str, args: &[Value]) -> Result<Value, String> {
        self.connected()?;
        match method {
            "prepare-gpu-process-stop" | "stop-gpu-process" => {
                self.gpu_process_action(method, args).await
            }
            "prepare-job-cancel" | "cancel-job" => self.job_action(method, args).await,
            "read-job-log" => self.read_job_log(args).await,
            "read-job-resources" => self.read_job_resources(args).await,
            "prepare-tmp-cleanup" | "cleanup-tmp" => self.storage_action(method, args).await,
            _ => Err("不支持的远程操作".into()),
        }
    }
    async fn gpu_process_action(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        if method == "stop-gpu-process" {
            let token = args.first().and_then(Value::as_str).unwrap_or("");
            let ticket = self.gpu_stop_tokens.lock().await.remove(token).ok_or("结束进程确认已过期，请重新确认")?;
            if ticket.expires <= now() { return Err("结束进程确认已过期，请重新确认".into()); }
            let command = gpu_process::stop_command(&ticket, args.get(1).and_then(Value::as_str).unwrap_or(""))?;
            let output = self.exec(&command, false).await.map_err(|e| e.message)?;
            if output.trim() != "LION_GPU_SIGNAL_SENT" { return Err("结束结果暂时无法确认，请刷新进程列表".into()); }
            self.refresh_gpu().await;
            return Ok(json!({"pid":ticket.pid,"signalled":true}));
        }
        let uuid = args.first().and_then(Value::as_str).ok_or("请选择当前 GPU 的进程")?;
        let pid = gpu_process::pid(args.get(1).unwrap_or(&Value::Null))?;
        let process = {
            let state = self.gpu.lock().await;
            let max_age = state["intervalSec"].as_u64().unwrap_or(5) * 1000 + 15_000;
            if !state["error"].is_null() || state["lastUpdated"].as_u64().is_none_or(|at| now().saturating_sub(at)>max_age) {
                return Err("GPU 进程列表已过期，请先刷新".into());
            }
            state["cards"].as_array().and_then(|cards| cards.iter().find(|card| card["uuid"] == uuid))
                .and_then(|card| card["processes"].as_array()).and_then(|processes| processes.iter().find(|p| p["pid"]==pid))
                .filter(|p| p["canStop"]==true).cloned().ok_or("只能结束自己的 GPU 进程")?
        };
        let output = self.exec(&gpu_process::query(&[pid])?, false).await.map_err(|e| e.message)?;
        let details = gpu_process::parse(&output, &[pid])?;
        let live = details.get(&pid).ok_or("进程已经退出，请刷新列表")?;
        if live["canStop"]!=true || live["uid"]!=process["uid"] || live["startTicks"]!=process["startTicks"] {
            return Err("进程已变化，请重新确认".into());
        }
        self.connected()?;
        let expires = now() + TOKEN_LIFETIME;
        let token = uuid::Uuid::new_v4().to_string();
        let mut tokens = self.gpu_stop_tokens.lock().await;
        tokens.retain(|_, ticket| ticket.expires > now());
        if tokens.len() >= 64 { return Err("请关闭已有确认框后重试".into()); }
        tokens.insert(token.clone(), StopTicket { pid, uid:live["uid"].as_u64().unwrap() as u32,
            started:live["startTicks"].as_str().unwrap_or("").parse().map_err(|_| "进程已变化，请重新确认")?, expires });
        Ok(json!({"token":token,"expiresAt":expires,"pid":pid,"username":live["username"],"name":process["name"]}))
    }
    async fn read_job_resources(&self, args: &[Value]) -> Result<Value, String> {
        let job_id = args
            .first()
            .and_then(Value::as_str)
            .ok_or("作业 ID 格式不正确")?;
        let id = validate_job_id(job_id)?;
        let epoch = self.slurm_epoch.load(Ordering::SeqCst);
        let row = self.check_job(job_id, epoch).await?;
        let output = self
            .exec(&id.info_command(), false)
            .await
            .map_err(|error| error.message)?;
        self.check_job(job_id, epoch).await?;
        parse_job_resources(&output, &id, &row)
    }
    async fn read_job_log(&self, args: &[Value]) -> Result<Value, String> {
        let job_id = args
            .first()
            .and_then(Value::as_str)
            .ok_or("作业 ID 格式不正确")?;
        let id = validate_job_id(job_id)?;
        let stream = match args.get(1).and_then(Value::as_str) {
            Some("stdout") => 0,
            Some("stderr") => 1,
            _ => return Err("Slurm 日志类型无效".into()),
        };
        let (file_id, offset) = match args.get(2) {
            None | Some(Value::Null) => ("", 0),
            Some(cursor) => {
                let file_id = cursor["fileId"]
                    .as_str()
                    .filter(|value| job_log_file_id(value))
                    .ok_or("Slurm 日志位置无效")?;
                let offset = cursor["offset"]
                    .as_u64()
                    .filter(|value| *value <= SAFE_INTEGER)
                    .ok_or("Slurm 日志位置无效")?;
                (file_id, offset)
            }
        };
        let epoch = self.slurm_epoch.load(Ordering::SeqCst);
        let row = self.check_job(job_id, epoch).await?;
        if !matches!(row["stateCode"].as_str(), Some("R" | "RUNNING")) {
            return Err("只能查看自己正在运行的 Slurm 作业日志".into());
        }
        let username = text(&*self.profile.lock().await, "username");
        let details = self
            .exec(&id.info_command(), false)
            .await
            .map_err(|error| error.message)?;
        let paths = job_log_paths(&details, &id, &username)?;
        let shared = paths[0].is_some() && paths[0] == paths[1];
        self.check_job(job_id, epoch).await?;
        let Some(path) = paths[stream].filter(|path| *path != "/dev/null") else {
            return Ok(json!({"status": "unconfigured", "shared": false}));
        };
        let command = format!(
            "bash -o pipefail -c {} -- {} {offset} {} {JOB_LOG_LIMIT}",
            quote(READ_JOB_LOG), quote(path), quote(file_id),
        );
        let output = self.exec(&command, false).await.map_err(|error| error.message)?;
        self.check_job(job_id, epoch).await?;
        job_log_response(&output, shared)
    }

    async fn job_action(self: &Arc<Self>, method: &str, args: &[Value]) -> Result<Value, String> {
        let job_id = args
            .first()
            .and_then(Value::as_str)
            .ok_or("作业 ID 格式不正确")?;
        let id = validate_job_id(job_id)?;
        let epoch = self.slurm_epoch.load(Ordering::SeqCst);
        self.check_job(job_id, epoch).await?;
        let _gate = self.job_gate.lock().await;
        self.check_job(job_id, epoch).await?;
        let username = text(&*self.profile.lock().await, "username");
        let prepared = if method == "cancel-job" {
            // Consume before any await or mutation: a network failure cannot replay cancellation.
            let token = args.get(1).and_then(Value::as_str).unwrap_or("");
            let entry = self
                .tokens
                .lock()
                .await
                .remove(token)
                .ok_or("删除确认已失效，请重新确认")?;
            if entry.purpose != "cancel"
                || entry.job_id != job_id
                || entry.owner != username
                || entry.expires <= now()
                || entry.epoch != epoch
            {
                return Err("删除确认已失效，请重新确认".into());
            }
            Some(entry)
        } else {
            None
        };
        let output = self
            .exec(&id.info_command(), false)
            .await
            .map_err(|e| e.message)?;
        self.check_job(job_id, epoch).await?;
        let owned = assert_owned_info(&output, &id, &username)?;
        if let Some(prepared) = prepared {
            if owned.uid != prepared.uid || owned.owner != prepared.owner {
                return Err("作业所属用户已变化，请重新确认".into());
            }
            self.exec(&format!("scancel {}", literal(&id.command_id)), false)
                .await
                .map_err(|e| e.message)?;
            self.connected()?;
            self.event("info", &format!("已请求取消自己的作业 {job_id}"));
            self.refresh_slurm().await;
            Ok(json!({"jobId":job_id,"cancelled":true}))
        } else {
            let expires = now() + TOKEN_LIFETIME;
            let token = self
                .token(
                    Confirmation {
                        purpose: "cancel",
                        job_id: job_id.into(),
                        owner: owned.owner.clone(),
                        uid: owned.uid,
                        expires,
                        epoch,
                    },
                    64,
                )
                .await;
            let mut value =
                json!({"jobId":job_id,"owner":owned.owner,"token":token,"expiresAt":expires});
            if let Some(priority) = owned.priority {
                value["priority"] = json!(priority);
            }
            Ok(value)
        }
    }
    async fn storage_action(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        if !self.storage_enabled {
            return Err("SSH 未连接或空间操作已禁用".into());
        }
        let _gate = self.storage_action_gate.lock().await;
        self.connected()?;
        let username = text(&*self.profile.lock().await, "username");
        if method == "prepare-tmp-cleanup" {
            let output = self
                .exec(&build_tmp_preview(), true)
                .await
                .map_err(|e| e.message)?;
            self.connected()?;
            let mut preview = parse_tmp_preview(&output)?;
            let uid = preview["uid"].as_u64().ok_or("用户 UID 不正确")?;
            valid_uid(uid, false)?;
            if preview["bytes"].is_null() {
                return Err("无法读取临时目录，暂不能确认清理范围".into());
            }
            let expires = now() + TOKEN_LIFETIME;
            let token = self
                .token(
                    Confirmation {
                        purpose: "cleanup",
                        job_id: String::new(),
                        owner: username.clone(),
                        uid: uid.to_string(),
                        expires,
                        epoch: 0,
                    },
                    32,
                )
                .await;
            merge(
                &mut preview,
                json!({"username":username,"root":"/tmp","token":token,"expiresAt":expires}),
            );
            Ok(preview)
        } else {
            let token = args.first().and_then(Value::as_str).unwrap_or("");
            let prepared = self
                .tokens
                .lock()
                .await
                .remove(token)
                .ok_or("清理确认已失效，请重新确认")?;
            if prepared.purpose != "cleanup"
                || prepared.owner != username
                || prepared.expires <= now()
            {
                return Err("清理确认已失效，请重新确认".into());
            }
            let uid = prepared.uid.parse::<u64>().map_err(|_| "用户 UID 不正确")?;
            let output = self
                .exec(&build_tmp_cleanup(uid)?, true)
                .await
                .map_err(|e| e.message)?;
            self.connected()?;
            let result = parse_tmp_cleanup(&output)?;
            if result["uid"] != uid {
                return Err("服务器返回的用户 UID 不一致，请手动检查清理结果".into());
            }
            let partial = result["partial"] == true;
            self.event(
                if partial { "warning" } else { "info" },
                &format!(
                    "已清理自己的 /tmp 文件及空目录，共 {} 项{}",
                    result["deletedCount"],
                    if partial {
                        "（部分内容未清理）"
                    } else {
                        ""
                    }
                ),
            );
            // Wake the independent scanner after releasing this serialized operation.
            self.storage.lock().await["nextPollAt"] = json!(now());
            self.storage_notify.notify_one();
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::CommandOutput;

    fn options() -> Value {
        json!({"stableSamples":2})
    }
    fn slurm_row(values: &[&str]) -> String {
        let widths = [18, 9, 8, 8, 2, 10, 6];
        values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                if i < widths.len() {
                    format!("{:>width$}", v, width = widths[i])
                } else {
                    v.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn queue() -> String {
        format!(
            "{}\n{}\n{}\n",
            slurm_row(&[
                "JOBID",
                "PARTITION",
                "NAME",
                "USER",
                "ST",
                "TIME",
                "NODES",
                "NODELIST(REASON)"
            ]),
            slurm_row(&[
                "4201",
                "gpu",
                "train",
                "research",
                "R",
                "1:02:03",
                "2",
                "gpu[01-02]"
            ]),
            slurm_row(&[
                "4202",
                "gpu",
                "next",
                "research",
                "PD",
                "0:00",
                "1",
                "(Resources)"
            ])
        )
    }
    fn info(owner: &str, uid: &str, id: &str, fields: &str) -> String {
        format!("JobId={id} JobName=training {fields}\n   UserId={owner}({uid}) GroupId=research(1001)\n   Priority=12000 Account=research QOS=normal\n   JobState=RUNNING Reason=None\n")
    }
    fn summary(processes: bool, truncated: bool) -> String {
        let mut value =
            String::from("| NVIDIA-SMI 580.95.05 Driver Version: 580.95.05 CUDA Version: 13.0 |\n");
        for index in 0..8 {
            value+=&format!("| {index}  NVIDIA GeForce RTX 4090       Off |   00000000:18:00.0 Off | Off |\n|  0% 32C P8 26W / 450W | 19MiB / 24564MiB | 0% Default |\n| | | N/A |\n+---+---+---+\n");
        }
        if processes {
            value+="| Processes: |\n| GPU GI CI PID Type Process name GPU Memory |\n|============================|\n";
            for index in 0..8 {
                value += &format!(
                    "| {index} N/A N/A {} G /usr/lib/xorg/Xorg 4MiB |\n",
                    1000 + index
                );
            }
            value+="| 0 N/A N/A 2000 C python 15MiB |\n| 1 N/A N/A 2001 C+G python 15MiB |\n| 2 N/A N/A 2002 M nvidia-cuda-mps-server 15MiB |\n";
            if !truncated {
                value += "+----------------------------+\n";
            }
        }
        value
    }
    #[test]
    fn csv_quoted_fields_multiline_and_incomplete_output() {
        assert_eq!(
            parse_csv("\u{feff}0,\"a,b\",\"x\"\"y\"\r\n1,\"multi\nline\", z\n").unwrap(),
            vec![vec!["0", "a,b", "x\"y"], vec!["1", "multi\nline", "z"]]
        );
        assert!(parse_csv("0,\"half").is_err());
        assert!(parse_gpu_rows("0, GPU-a, name, 10, 0\n").is_err());
        assert!(parse_gpu_rows("").is_err());
        assert!(parse_compute_rows("GPU-a, wrong,python,10").is_err());
    }
    #[test]
    fn gpu_stability_and_compute_and_unknown_measurements_fail_closed() {
        let rows =
            parse_gpu_rows("1, GPU-b, RTX 4090, 24564, 19, 0\n0, GPU-a, RTX 4090, 24564, 0, 0\n")
                .unwrap();
        let first = summarize_gpu(&rows, &[], &options(), &[]);
        assert_eq!(first["cards"][0]["uuid"], "GPU-a");
        assert_eq!(first["idleCount"], 0);
        let second = summarize_gpu(&rows, &[], &options(), first["cards"].as_array().unwrap());
        assert_eq!(second["idleCount"], 2);
        let compute = parse_compute_rows("GPU-a,123,python,0\n").unwrap();
        let busy = summarize_gpu(
            &rows,
            &compute,
            &options(),
            second["cards"].as_array().unwrap(),
        );
        assert_eq!(busy["idleCount"], 1);
        let mig = parse_compute_rows("MIG-unmapped,123,python,0\n").unwrap();
        assert_eq!(
            summarize_gpu(&rows, &mig, &options(), &[])["cards"][1]["idleCandidate"],
            false
        );
        let unknown = parse_gpu_rows("0,GPU-a,RTX,N/A,N/A,N/A").unwrap();
        assert_eq!(
            summarize_gpu(&unknown, &[], &json!({"stableSamples":1}), &[])["idleCount"],
            0
        );
    }
    #[test]
    fn summary_display_processes_allow_idle_compute_and_mps_do_not() {
        let (rows, processes, complete) = parse_summary(&summary(true, false)).unwrap();
        assert!(complete);
        assert_eq!(rows.len(), 8);
        assert_eq!(processes.len(), 3);
        let value = summarize_gpu(&rows, &processes, &json!({"stableSamples":1}), &[]);
        assert_eq!(value["idleCount"], 5);
        for malformed in [
            summary(false, false),
            summary(true, true),
            summary(true, false).replace("2002 M", "2002 UNKNOWN"),
        ] {
            let (rows, processes, complete) = parse_summary(&malformed).unwrap();
            assert!(!complete);
            assert_eq!(
                summarize_gpu(&rows, &processes, &json!({"stableSamples":1}), &[])["idleCount"],
                0
            );
        }
        assert!(parse_summary("not a summary").is_err());
    }
    #[test]
    fn gpu_process_table_keeps_graphics_apps_but_filters_xorg() {
        let output = summary(true, false).replace("2000 C python", "2000 G /usr/bin/browser");
        let (rows, processes, complete) = parse_summary(&output).unwrap();
        assert!(complete);
        assert_eq!(processes.len(), 3);
        assert!(processes.iter().all(|process| !text(process, "name").ends_with("Xorg")));
        let value = summarize_gpu(&rows, &processes, &json!({"stableSamples":1}), &[]);
        assert_eq!(value["cards"][0]["processes"][0]["type"], "G");
        assert_eq!(value["cards"][0]["computeProcesses"].as_array().unwrap().len(), 0);
    }
    #[test]
    fn capability_absence_requires_an_explicit_device_diagnostic() {
        assert_eq!(
            gpu_availability(&QueryError::new("No devices were found")),
            "absent"
        );
        assert_eq!(
            gpu_availability(&QueryError::new("bash: nvidia-smi: command not found")),
            "unavailable"
        );
        for message in [
            "Failed to initialize NVML",
            "couldn't communicate with the NVIDIA driver",
            "permission denied",
            "query timeout",
        ] {
            assert_eq!(gpu_availability(&QueryError::new(message)), "unknown");
        }
        assert_eq!(
            slurm_availability(&QueryError::new(
                "squeue: Unable to contact slurm controller"
            )),
            "available"
        );
        assert_eq!(
            slurm_availability(&QueryError::new("squeue: command not found")),
            "unavailable"
        );
    }
    #[test]
    fn slurm_parses_default_queue_and_preserves_full_names_and_federation() {
        let jobs = parse_squeue(&queue()).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0]["stateLabel"], "运行中");
        assert_eq!(jobs[1]["reasonLabel"], "等待可用资源");
        let long=queue()+"4203 gpu long training name research_user_long PD 0:00 1 (ReqNodeNotAvail, UnavailableNodes:gpu[01,03])\n";
        let jobs = parse_squeue(&long).unwrap();
        assert_eq!(jobs[2]["name"], "long training name");
        assert_eq!(jobs[2]["user"], "research_user_long");
        assert_eq!(
            jobs[2]["reasonLabel"],
            "指定节点当前不可用；不可用节点：gpu[01,03]"
        );
        let cluster = parse_squeue(&format!("CLUSTER: remote\n{}", queue())).unwrap();
        assert_eq!(cluster[0]["cluster"], "remote");
        assert!(parse_squeue("JOBID PARTITION OTHER HEADER").is_err());
        assert!(parse_squeue("squeue: controller unavailable").is_err());
        assert!(parse_squeue(&(queue() + "bad row\n")).is_err());
    }
    #[test]
    fn slurm_translates_state_and_dynamic_reason_families() {
        assert_eq!(translate_state("OUT_OF_MEMORY+"), ("内存不足", "negative"));
        assert_eq!(translate_state("NEW_STATE"), ("未知状态", "neutral"));
        assert_eq!(translate_reason("AssocGrpCpuLimit,QOSMaxMemoryPerUser,MaxJobsPerAccount"),"关联配额的处理器总量已达上限；服务质量配额的单用户内存请求超过上限；超过服务质量配额的单账户运行作业数上限");
        assert_eq!(
            translate_reason("Dependency:afterok:4201,NewReason"),
            "等待依赖作业满足条件：afterok:4201；未知原因"
        );
        assert_eq!(
            squeue_command("tester", "mine").unwrap(),
            format!("{SQUEUE_COMMAND} -u tester")
        );
        assert_eq!(
            squeue_command("a; id", "mine").unwrap(),
            format!("{SQUEUE_COMMAND} -u 'a; id'")
        );
        assert!(squeue_command("test\nid", "mine").is_err());
    }
    #[test]
    fn job_ids_are_bounded_and_cannot_add_shell_commands_or_arguments() {
        let id = validate_job_id("4201_[0-8:2,11,15-19%3]").unwrap();
        assert_eq!(id.kind, "array-group");
        assert_eq!(id.command_id, "4201_[0-8:2,11,15-19]");
        assert_eq!(id.info_command(), "scontrol show job 4201");
        assert_eq!(literal(&id.command_id), "'4201_[0-8:2,11,15-19]'");
        for id in [
            "",
            "0",
            "-1",
            "--user=other",
            "4201; id",
            "4201\nid",
            "$(id)",
            "4201.batch",
            "4201,4202",
            "4201_[9-1]",
            "4201_[1-9:0]",
            "4201_[1-9%0]",
            "4201_[1]'",
            "4201_1+",
        ] {
            assert!(validate_job_id(id).is_err(), "{id}");
        }
    }
    #[test]
    fn ownership_uses_authoritative_userid_and_exact_job_family() {
        let output = info("research_user_long", "1001", "4201", "");
        assert!(assert_owned_info(
            &output,
            &validate_job_id("4201").unwrap(),
            "research_user_long"
        )
        .is_ok());
        assert!(assert_owned_info(&output, &validate_job_id("4201").unwrap(), "research").is_err());
        assert!(assert_owned_info(
            &output,
            &validate_job_id("4202").unwrap(),
            "research_user_long"
        )
        .is_err());
        let array = info(
            "research_user_long",
            "1001",
            "4202",
            "ArrayJobId=4201 ArrayTaskId=2",
        );
        assert!(assert_owned_info(
            &array,
            &validate_job_id("4201_2").unwrap(),
            "research_user_long"
        )
        .is_ok());
        assert!(assert_owned_info(
            &array,
            &validate_job_id("4201_3").unwrap(),
            "research_user_long"
        )
        .is_err());
        assert!(assert_owned_info(
            &array,
            &validate_job_id("4201_[1-3%2]").unwrap(),
            "research_user_long"
        )
        .is_ok());
        let het = info(
            "research_user_long",
            "1001",
            "4210",
            "HetJobId=4201 HetJobOffset=1",
        );
        assert!(assert_owned_info(
            &het,
            &validate_job_id("4201+1").unwrap(),
            "research_user_long"
        )
        .is_ok());
        assert!(assert_owned_info(
            &het,
            &validate_job_id("4201+0").unwrap(),
            "research_user_long"
        )
        .is_err());
        assert!(parse_job_info(&(output.clone() + " UserId=other(1002)\n")).is_err());
        assert!(parse_job_info(&info(
            "research_user_long",
            "1001",
            "4201",
            "ArrayJobId=4201 ArrayJobId=4301"
        ))
        .is_err());
    }
    #[test]
    fn slurm_reads_priority_with_each_job_and_keeps_other_fields_when_missing() {
        let output = queue();
        let mut lines = output.lines();
        let header = lines.next().unwrap();
        let running = lines.next().unwrap();
        let pending = lines.next().unwrap();
        let output = format!(
            "PRIORITY|USER|{header}\n0|research_user_long|{running}\n4294967295|tester|{pending}\nCLUSTER: remote\nPRIORITY|{header}\nN/A|{pending}\n"
        );
        let jobs = parse_squeue(&output).unwrap();
        assert_eq!(jobs[0]["priority"], 0);
        assert_eq!(jobs[0]["user"], "research_user_long");
        assert_eq!(jobs[0]["nodeList"], "gpu[01-02]");
        assert_eq!(jobs[1]["priority"], 4294967295u64);
        assert_eq!(jobs[2]["cluster"], "remote");
        assert_eq!(jobs[2]["priority"], Value::Null);
        assert_eq!(jobs[2]["reasonCode"], "Resources");
    }
    #[test]
    fn storage_aggregates_allocated_bytes_and_partial_results_strictly() {
        let state = parse_storage_scan(
            "LION_STORAGE_V1\t1001\nHOME\t4096\t2\t1\t0\nTMP\t8192\t3\t2\t0\n",
            "tester",
        )
        .unwrap();
        assert_eq!(state["homePath"], "/home/tester");
        assert_eq!(state["totalBytes"], 12288);
        assert_eq!(state["partial"], false);
        let missing = parse_storage_scan(
            "LION_STORAGE_V1\t1001\nHOME\t4096\t2\t1\t0\nTMP\t0\t0\t0\t256\n",
            "tester",
        )
        .unwrap();
        assert!(missing["tmpBytes"].is_null());
        assert_eq!(missing["totalBytes"], 4096);
        assert_eq!(missing["partial"], false);
        assert_eq!(missing["warnings"], json!([]));
        for (tmp_row, expected_total) in [("8192\t3\t2\t0", 8192), ("0\t0\t0\t256", 0)] {
            let skipped = parse_storage_scan(
                &format!("LION_STORAGE_V1\t1001\nHOME\t0\t0\t0\t256\nTMP\t{tmp_row}\n"),
                "tester",
            )
            .unwrap();
            assert!(skipped["homeBytes"].is_null());
            assert_eq!(skipped["totalBytes"], expected_total);
            assert_eq!(skipped["partial"], false);
            assert_eq!(skipped["warnings"], json!([]));
        }
        let unreadable = parse_storage_scan(
            "LION_STORAGE_V1\t1001\nHOME\t4096\t2\t1\t0\nTMP\t0\t0\t0\t1\n",
            "tester",
        )
        .unwrap();
        assert!(unreadable["tmpBytes"].is_null());
        assert_eq!(unreadable["totalBytes"], 4096);
        assert_eq!(unreadable["partial"], false);
        assert_eq!(unreadable["warnings"], json!([]));
        let partial = parse_storage_scan(
            "LION_STORAGE_V1\t1001\nHOME\t4096\t2\t1\t0\nTMP\t512\t1\t1\t1\n",
            "tester",
        )
        .unwrap();
        assert_eq!(partial["totalBytes"], 4608);
        assert_eq!(partial["partial"], true);
        assert_eq!(partial["warnings"].as_array().unwrap().len(), 1);
        let state = parse_storage_scan(
            "LION_STORAGE_V1\t1001\nHOME\t0\t0\t0\t1\nTMP\t8192\t3\t2\t0\n",
            "tester",
        )
        .unwrap();
        assert!(state["homeBytes"].is_null());
        assert!(state["totalBytes"].is_null());
        assert_eq!(state["partial"], true);
        for output in [
            "LION_STORAGE_V1\t1001\nHOME\t0\t0\t0\t127\nTMP\t0\t0\t0\t0\n",
            "LION_STORAGE_V1\t1001\nHOME\t0\t1\t2\t0\nTMP\t0\t0\t0\t0\n",
            "LION_STORAGE_V1\t1001\nHOME\t9007199254740992\t2\t1\t0\nTMP\t0\t0\t0\t0\n",
            "LION_STORAGE_V1\t1001\nHOME\t512\t1\t1\t256\nTMP\t0\t0\t0\t0\n",
            "LION_STORAGE_V1\t1001\nHOME\t4096\t2\t1\t0\nTMP\t512\t1\t1\t256\n",
        ] {
            assert!(parse_storage_scan(output, "tester").is_err());
        }
        assert!(home_path("../tester").is_err());
        assert!(home_path("a\\b").is_err());
        assert!(build_tmp_cleanup(0).is_err());
    }
    #[test]
    fn storage_shell_restricts_traversal_ownership_and_deletion() {
        let scan = build_storage_scan("test'er; id").unwrap();
        assert!(scan.contains("'/home/test'\"'\"'er; id'"));
        assert!(scan.contains("find -H"));
        assert!(scan.contains("find -P '/tmp' -xdev -mindepth 1"));
        assert!(scan.contains("seen[$2 \":\" $3]"));
        assert!(scan.contains("$4 * 512"));
        let cleanup = build_tmp_cleanup(1001).unwrap();
        assert!(cleanup.contains("PATH=/usr/bin:/bin"));
        assert!(cleanup.contains("-execdir /bin/sh -c"));
        assert!(cleanup.contains("-maxdepth 0 -uid"));
        assert!(cleanup.contains("-type d -empty"));
        assert!(cleanup.contains("[ -L /tmp ]"));
        assert!(cleanup.contains("! -readable -o ! -executable"));
        assert!(cleanup.contains("[ \"$uid\" != '1001' ]"));
        assert!(!cleanup.contains("rm -rf"));
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn real_gnu_find_fixture_preserves_targets_and_deduplicates_allocated_blocks() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let bash = if cfg!(windows) {
            r"C:\Program Files\Git\bin\bash.exe"
        } else {
            "/bin/bash"
        };
        if !std::path::Path::new(bash).is_file() {
            return;
        }
        fn shell(bash: &str, script: &str) -> std::process::Output {
            let mut child = Command::new(bash)
                .args(["--noprofile", "--norc", "-s"])
                .env("MSYS", "")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        }
        let temp_base = std::env::temp_dir().canonicalize().unwrap();
        let fixture = temp_base.join(format!("lion-ssh-storage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&fixture).unwrap();
        struct Fixture(std::path::PathBuf, std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                // This exact generated directory is the only recursive cleanup
                // target. remove_dir_all unlinks symlinks without following them.
                if let Ok(resolved) = self.0.canonicalize() {
                    assert_eq!(resolved.parent(), Some(self.1.as_path()));
                    assert!(resolved
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("lion-ssh-storage-"));
                    std::fs::remove_dir_all(resolved).unwrap();
                }
            }
        }
        let _fixture_guard = Fixture(fixture.clone(), temp_base);
        let home = fixture.join("home/tester");
        let tmp = fixture.join("tmp");
        let outside = fixture.join("outside");
        for directory in [&home, &tmp, &outside] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::create_dir(tmp.join("nested")).unwrap();
        std::fs::write(home.join("home-data"), vec![b'H'; 8192]).unwrap();
        std::fs::write(outside.join("marker"), vec![b'X'; 4096]).unwrap();
        std::fs::write(tmp.join("space and $brackets[1]"), vec![b'T'; 8192]).unwrap();
        std::fs::write(tmp.join("nested/own-data"), b"temporary").unwrap();
        std::fs::hard_link(outside.join("marker"), tmp.join("hardlink")).unwrap();
        std::fs::hard_link(outside.join("marker"), tmp.join("hardlink-two")).unwrap();
        let slash = |path: &std::path::Path| {
            path.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches("//?/")
                .to_owned()
        };
        let shell_tmp = slash(&tmp);
        let shell_home = slash(&home);
        let shell_outside = slash(&outside);
        // MSYS ln may copy a directory when native symlink privileges are
        // disabled. A Windows junction requires no symlink privilege and GNU
        // find correctly sees it as a directory link under -P.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let junction = Command::new("cmd.exe")
                .args(["/C", "mklink", "/J"])
                .arg(tmp.join("directory-link"))
                .arg(&outside)
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                junction.status.success(),
                "{}",
                String::from_utf8_lossy(&junction.stderr)
            );
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(&outside, tmp.join("directory-link")).unwrap();
        }
        let links = shell(
            bash,
            &format!(
                "ln -s {} {}\ntest -L {}\n",
                quote(&format!("{shell_outside}/marker")),
                quote(&format!("{shell_tmp}/file-link")),
                quote(&format!("{shell_tmp}/directory-link"))
            ),
        );
        assert!(
            links.status.success(),
            "{}",
            String::from_utf8_lossy(&links.stderr)
        );
        let uid_result = shell(bash, "id -u\n");
        let uid = String::from_utf8(uid_result.stdout)
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap();
        if uid == 0 {
            return;
        } // Cleanup deliberately refuses root on Linux too.
        let isolated = |script: String| {
            // On Linux the generated home path itself starts with /tmp, so
            // replace the original /tmp references before inserting that path.
            script
                .replace("/tmp", &shell_tmp)
                .replace("/home/tester", &shell_home)
        };
        let scan = shell(bash, &isolated(build_storage_scan("tester").unwrap()));
        assert!(
            scan.status.success(),
            "{}",
            String::from_utf8_lossy(&scan.stderr)
        );
        let scan_stdout = String::from_utf8(scan.stdout).unwrap();
        let scan_stderr = String::from_utf8_lossy(&scan.stderr);
        let state = parse_storage_scan(&scan_stdout, "tester").unwrap_or_else(|error| {
            panic!("{error}; scan stdout: {scan_stdout:?}; scan stderr: {scan_stderr:?}")
        });
        assert_eq!(
            state["partial"], false,
            "scan stdout: {scan_stdout:?}; scan stderr: {scan_stderr:?}"
        );
        // A denied stat (e.g. /tmp/fuse) happens before -prune can run.
        // Ignore only access failures; retain unrelated failures and never
        // interpret error text, including newlines in filenames, as entries.
        for (diagnostic, partial) in [
            ("find: '/tmp/fuse': Permission denied", false),
            ("find: '/tmp/fuse': Operation not permitted", false),
            ("find: '/tmp/fuse': Permission denied\nfind: '/tmp/io': Input/output error", true),
            ("find: '/tmp/fuse': Permission denied\nENTRY\t1\t2\t999999999\tf", true),
            ("", true),
        ] {
            let script = format!(
                "find() {{ printf '%s' {} >&2; command find \"$@\"; return 1; }}\n{}",
                quote(diagnostic),
                isolated(build_storage_scan("tester").unwrap())
            );
            let output = shell(bash, &script);
            assert!(output.status.success());
            assert!(output.stderr.is_empty());
            let scanned = parse_storage_scan(&String::from_utf8(output.stdout).unwrap(), "tester")
                .unwrap();
            assert_eq!(scanned["homeBytes"], state["homeBytes"]);
            assert_eq!(scanned["tmpBytes"], state["tmpBytes"]);
            assert_eq!(scanned["totalBytes"], state["totalBytes"]);
            assert_eq!(scanned["partial"], partial, "{diagnostic}");
            assert_eq!(scanned["warnings"].as_array().unwrap().is_empty(), !partial);
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            // An owned but unreadable directory must not add even its own blocks.
            let blocked = [home.join("blocked"), tmp.join("blocked")];
            for directory in &blocked {
                std::fs::create_dir(directory).unwrap();
                std::fs::write(directory.join("excluded"), vec![b'X'; 65536]).unwrap();
                std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            let skipped = shell(bash, &isolated(build_storage_scan("tester").unwrap()));
            for directory in &blocked {
                std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
                std::fs::remove_file(directory.join("excluded")).unwrap();
                std::fs::remove_dir(directory).unwrap();
            }
            assert!(skipped.status.success());
            assert!(skipped.stderr.is_empty());
            assert_eq!(
                parse_storage_scan(&String::from_utf8(skipped.stdout).unwrap(), "tester").unwrap(),
                state
            );
        }
        let missing = shell(
            bash,
            &isolated(build_storage_scan("tester").unwrap())
                .replace(&shell_tmp, &format!("{shell_tmp}/absent")),
        );
        assert!(missing.status.success());
        assert!(missing.stderr.is_empty());
        let missing =
            parse_storage_scan(&String::from_utf8(missing.stdout).unwrap(), "tester").unwrap();
        assert!(missing["tmpBytes"].is_null());
        assert_eq!(missing["totalBytes"], state["homeBytes"]);
        assert_eq!(missing["warnings"], json!([]));
        let preview = shell(bash, &isolated(build_tmp_preview()));
        let preview = parse_tmp_preview(&String::from_utf8(preview.stdout).unwrap()).unwrap();
        assert_eq!(preview["fileCount"], 6); // Two hardlinks, two symlinks, and two ordinary files.
        let stat = shell(
            bash,
            &format!(
                "stat -c '%d:%i %b %B' {} {} {} {} {} {} {}\n",
                quote(&format!("{shell_tmp}/space and $brackets[1]")),
                quote(&format!("{shell_tmp}/hardlink")),
                quote(&format!("{shell_tmp}/hardlink-two")),
                quote(&format!("{shell_tmp}/nested")),
                quote(&format!("{shell_tmp}/nested/own-data")),
                quote(&format!("{shell_tmp}/file-link")),
                quote(&format!("{shell_tmp}/directory-link"))
            ),
        );
        assert!(stat.status.success());
        let mut seen = HashSet::new();
        let mut expected_bytes = 0u64;
        for line in String::from_utf8(stat.stdout).unwrap().lines() {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if seen.insert(fields[0].to_owned()) {
                // MSYS stat reports %b in 1024-byte units, whereas GNU find
                // keeps its documented 512-byte %b units on this platform.
                expected_bytes +=
                    fields[1].parse::<u64>().unwrap() * fields[2].parse::<u64>().unwrap();
            }
        }
        assert_eq!(state["tmpBytes"], expected_bytes);
        let bad_uid = shell(bash, &isolated(build_tmp_cleanup(uid + 1).unwrap()));
        assert!(!bad_uid.status.success());
        assert!(tmp.join("hardlink").is_file());
        let cleaned = shell(bash, &isolated(build_tmp_cleanup(uid).unwrap()));
        assert!(
            cleaned.status.success(),
            "{}",
            String::from_utf8_lossy(&cleaned.stderr)
        );
        let cleaned = parse_tmp_cleanup(&String::from_utf8(cleaned.stdout).unwrap()).unwrap();
        assert_eq!(cleaned["partial"], false);
        assert!(cleaned["deletedCount"].as_u64().unwrap() >= 7);
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(outside.join("marker")).unwrap(),
            vec![b'X'; 4096]
        );
        assert_eq!(
            std::fs::read(home.join("home-data")).unwrap(),
            vec![b'H'; 8192]
        );
    }

    struct Fake {
        commands: Mutex<Vec<String>>,
        owner: Mutex<String>,
        uid: Mutex<String>,
        fail_cancel: AtomicBool,
        pause: AtomicBool,
        entered: Notify,
        resume: Notify,
        absent: AtomicBool,
        gpu_started: AtomicU64,
    }
    impl Fake {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                commands: Mutex::new(Vec::new()),
                owner: Mutex::new("research_user_long".into()),
                uid: Mutex::new("1001".into()),
                fail_cancel: AtomicBool::new(false),
                pause: AtomicBool::new(false),
                entered: Notify::new(),
                resume: Notify::new(),
                absent: AtomicBool::new(false),
                gpu_started: AtomicU64::new(77),
            })
        }
    }
    #[async_trait::async_trait]
    impl Executor for Fake {
        async fn exec(
            &self,
            command: &str,
            _timeout: Duration,
            _max_output: usize,
        ) -> Result<CommandOutput, String> {
            self.commands.lock().await.push(command.into());
            if self.pause.load(Ordering::SeqCst)
                && (command == GPU_QUERY
                    || command.starts_with("squeue -h")
                    || command.starts_with("srun ")
                    || command.starts_with("# Lion job gpu batch v1\n"))
            {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            let stdout = if command.starts_with("# Lion job gpu batch v1\n") {
                let nonce = re(r"__LION_JOB_([0-9a-fA-F]+)_START__")
                    .captures(command)
                    .map(|c| c[1].to_owned())
                    .expect("batch command must contain nonce");
                let job_re = re(r#"\( run_job ([1-9][0-9_+]*) (\d+) >"\$d/(\d+)\.out""#);
                let mut combined = String::new();
                for cap in job_re.captures_iter(command) {
                    let job_id = &cap[1];
                    let count = cap[2].parse::<usize>().unwrap_or(1);
                    let idx = &cap[3];
                    let (job_out, job_err, rc) = if job_id == "99" {
                        ("No devices were found".to_owned(), String::new(), 0)
                    } else {
                        let text = summary(true, false);
                        let mut interleaved = String::new();
                        for line in text.lines() {
                            for rank in 0..count {
                                interleaved.push_str(&format!("{rank}: {line}\n"));
                            }
                        }
                        (interleaved, String::new(), 0)
                    };
                    combined.push_str(&format!(
                        "__LION_JOB_{nonce}_START__ {idx}\n{job_out}\n__LION_JOB_{nonce}_ERR__ {idx}\n{job_err}\n__LION_JOB_{nonce}_END__ {idx} {rc}\n"
                    ));
                }
                combined
            } else if command.starts_with("# Lion GPU process query") {
                format!("LION_GPU_PROCESSES_V1\t1001\nPROCESS\t400\t{}\t{}\t60\t{}\nEND\n", self.uid.lock().await, self.owner.lock().await, self.gpu_started.load(Ordering::SeqCst))
            } else if command.starts_with("# Lion GPU process stop") {
                "LION_GPU_SIGNAL_SENT\n".into()
            } else if command.starts_with("scontrol") {
                if command.contains("grep -o") {
                    "Priority=12000\n".into()
                } else {
                    info(
                        &*self.owner.lock().await,
                        &*self.uid.lock().await,
                        "4201",
                        "",
                    )
                }
            } else if command == "scancel 4201" {
                if self.fail_cancel.load(Ordering::SeqCst) {
                    return Err("connection closed before acknowledgement".into());
                }
                String::new()
            } else if command.starts_with("srun --jobid=99 ") {
                "No devices were found".into()
            } else if command.starts_with("srun ") {
                let count = re(r"-N(\d+)")
                    .captures(command)
                    .and_then(|c| c[1].parse::<usize>().ok())
                    .unwrap_or(1);
                let text = summary(true, false);
                let lines: Vec<&str> = text.lines().collect();
                let mut interleaved = String::new();
                for line in lines {
                    for rank in 0..count {
                        interleaved.push_str(&format!("{rank}: {line}\n"));
                    }
                }
                interleaved
            } else if command.starts_with("squeue -h") {
                String::new()
            } else if command.starts_with("squeue") {
                queue()
            } else if command == GPU_QUERY {
                if self.absent.load(Ordering::SeqCst) {
                    return Err("No devices were found".into());
                }
                "0,GPU-a,RTX 4090,24564,19,0\n".into()
            } else if command == COMPUTE_QUERY {
                String::new()
            } else if command.starts_with("# Lion tmp preview") {
                "LION_TMP_PREVIEW_V1\t1001\nTMP\t4096\t2\t1\t0\n".into()
            } else if command.starts_with("# Lion tmp cleanup") {
                "LION_TMP_CLEANUP_V1\t1001\nRESULT\t2\t0\n".into()
            } else if command.starts_with("# Lion storage scan") {
                "LION_STORAGE_V1\t1001\nHOME\t4096\t2\t1\t0\nTMP\t8192\t3\t2\t0\n".into()
            } else {
                return Err(format!("Unexpected command: {command}"));
            };
            Ok(CommandOutput {
                stdout,
                stderr: String::new(),
                exit_code: Some(0),
            })
        }
    }
    async fn gpu_harness() -> (Arc<Monitor>, Arc<Fake>) {
        let (monitor, executor) = harness().await;
        *monitor.gpu.lock().await = json!({"intervalSec":5,"error":null,"lastUpdated":now(),"cards":[{"uuid":"GPU-a","processes":[{
            "pid":400,"name":"python","uid":1001,"username":"research_user_long","startTicks":"77","canStop":true
        }]}]});
        (monitor, executor)
    }
    #[tokio::test]
    async fn gpu_process_stop_rejects_changed_ownership_and_reused_pids() {
        let (monitor, executor) = gpu_harness().await;
        *executor.uid.lock().await = "1002".into();
        assert!(monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(400)]).await.is_err());
        *executor.uid.lock().await = "1001".into();
        executor.gpu_started.store(78, Ordering::SeqCst);
        assert!(monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(400)]).await.is_err());
        executor.gpu_started.store(77, Ordering::SeqCst);
        assert!(monitor.action("prepare-gpu-process-stop", &[json!("GPU-b"),json!(400)]).await.is_err());
        assert!(monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(401)]).await.is_err());
        monitor.gpu.lock().await["lastUpdated"] = json!(now()-30_000);
        assert!(monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(400)]).await.is_err());
        assert!(!executor.commands.lock().await.iter().any(|command|command.starts_with("# Lion GPU process stop")));
    }
    #[tokio::test]
    async fn gpu_process_stop_requires_one_use_confirmation_and_fixed_signal() {
        for (mode, signal) in [("terminate","TERM"),("kill","KILL")] {
            let (monitor, executor) = gpu_harness().await;
            let preview = monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(400)]).await.unwrap();
            let (other, _) = gpu_harness().await;
            assert!(other.action("stop-gpu-process", &[preview["token"].clone(),json!(mode)]).await.is_err());
            assert!(monitor.action("stop-gpu-process", &[preview["token"].clone(),json!(mode)]).await.is_ok());
            assert!(monitor.action("stop-gpu-process", &[preview["token"].clone(),json!(mode)]).await.is_err());
            let commands = executor.commands.lock().await;
            let commands = commands.iter().filter(|command|command.starts_with("# Lion GPU process stop")).collect::<Vec<_>>();
            assert_eq!(commands.len(),1);
            assert!(commands[0].contains(&format!("kill -{signal} 400 || exit 1")));
            assert!(commands[0].contains("1001 1001 1001 1001"));
            assert!(commands[0].contains("[ \"$1\" = '77' ]"));
        }
    }
    #[tokio::test]
    async fn gpu_process_stop_refuses_expired_confirmations_and_disconnects() {
        let (monitor, executor) = gpu_harness().await;
        let preview = monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(400)]).await.unwrap();
        monitor.gpu_stop_tokens.lock().await.get_mut(preview["token"].as_str().unwrap()).unwrap().expires = now()-1;
        assert!(monitor.action("stop-gpu-process", &[preview["token"].clone(),json!("kill")]).await.is_err());
        let preview = monitor.action("prepare-gpu-process-stop", &[json!("GPU-a"),json!(400)]).await.unwrap();
        monitor.cancel.cancel();
        assert!(monitor.action("stop-gpu-process", &[preview["token"].clone(),json!("kill")]).await.is_err());
        assert!(!executor.commands.lock().await.iter().any(|command|command.starts_with("# Lion GPU process stop")));
    }
    async fn harness() -> (Arc<Monitor>, Arc<Fake>) {
        let executor = Fake::new();
        let monitor = Monitor::new(
            json!({"id":"fixture","username":"research_user_long","gpu":{}}),
            executor.clone(),
            Arc::new(|_, _| {}),
        );
        monitor.refresh_slurm().await;
        (monitor, executor)
    }
    #[tokio::test]
    async fn sampling_deadline_never_claims_no_gpus() {
        let (m, exec) = harness().await;
        *m.running.lock().await = Some((now(), vec![json!({"id":"1"})]));
        exec.pause.store(true, Ordering::SeqCst);
        let sample = m
            .job_summary_until(
                "owner",
                &json!({}),
                &Value::Null,
                0,
                tokio::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(sample["partial"], true);
        assert_eq!(sample["probedJobCount"], 0);
        assert_eq!(sample["jobGpuStatus"], "error");
    }
    #[tokio::test]
    async fn cancelling_sample_keeps_new_scope_and_releases_queue_locks() {
        let (m, exec) = harness().await;
        exec.pause.store(true, Ordering::SeqCst);
        let poll = |m: Arc<Monitor>| tokio::spawn(async move { m.refresh_gpu().await });
        let wait = Duration::from_secs(2);
        let task = poll(m.clone());
        tokio::time::timeout(wait, exec.entered.notified())
            .await
            .unwrap();
        tokio::time::timeout(wait, m.set_gpu_scope("mine", json!({"scope":"mine"})))
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(wait, task).await.unwrap().unwrap();
        assert!(m.node_gpu.lock().await.is_null());
        assert_eq!(m.gpu.lock().await["effectiveScope"], "mine");
        m.running.lock().await.take();
        let task = poll(m.clone());
        tokio::time::timeout(wait, exec.entered.notified())
            .await
            .unwrap();
        assert!(m.running.try_lock().is_ok());
        tokio::time::timeout(wait, m.refresh_slurm()).await.unwrap();
        assert!(m.slurm_gate.try_lock().is_ok());
        m.set_gpu_scope("all", json!({"scope":"all"})).await.unwrap();
        tokio::time::timeout(wait, task).await.unwrap().unwrap();
        *m.running.lock().await = Some((now(), vec![json!({"id":"1"})]));
        m.set_gpu_scope("mine", json!({"scope":"mine"})).await.unwrap();
        let task = poll(m.clone());
        tokio::time::timeout(wait, exec.entered.notified())
            .await
            .unwrap();
        m.set_gpu_scope("all", json!({"scope":"all"})).await.unwrap();
        tokio::time::timeout(wait, task).await.unwrap().unwrap();
        assert_eq!(m.gpu.lock().await["effectiveScope"], "all");
    }
    #[tokio::test]
    async fn all_jobs_and_incomplete_hostlists() {
        let (m, _) = harness().await;
        m.set_gpu_scope("mine", json!({"scope":"mine"})).await.unwrap();
        *m.running.lock().await = Some((
            now(),
            (1..=9).map(|n| json!({"id":n.to_string()})).collect(),
        ));
        m.refresh_gpu().await;
        let state = m.gpu.lock().await.clone();
        assert_eq!(state["probedJobCount"], 9);
        assert_eq!(state["partial"], false);
        for nodes in [1, 2] {
            *m.running.lock().await = Some((
                now(),
                vec![json!({"id":"99","nodes":nodes,"nodeList":"bad;node"})],
            ));
            m.refresh_gpu().await;
            let g = m.gpu.lock().await.clone();
            assert_eq!(g["partial"], nodes == 2);
            assert_eq!(g["jobGpuStatus"] == "no-job-gpus", nodes == 1);
        }
    }
    #[test]
    fn unknown_ownership_is_not_an_empty_sample() {
        let mut g = json!({"cards":[{"processes":[{"username":"me","isOwn":false}]}]});
        scope_state(&mut g, &json!({"scope":"mine"}), "user-process", "me");
        assert_eq!(g["total"], 0);
        assert_eq!(g["ownershipUnknown"], false);
        g["processError"] = json!("unavailable");
        scope_state(&mut g, &json!({"scope":"mine"}), "user-process", "me");
        assert_eq!(g["partial"], true);
        assert_eq!(g["ownershipUnknown"], true);
        // Unresolved PID on a card not proven to belong to the user marks ownershipUnknown.
        let mut unresolved = json!({"cards":[{"processes":[{"pid":401,"name":"python"}]}]});
        scope_state(&mut unresolved, &json!({"scope":"mine"}), "user-process", "me");
        assert_eq!(unresolved["total"], 0);
        assert_eq!(unresolved["ownershipUnknown"], true);
        assert_eq!(unresolved["partial"], true);
        // An unresolved PID on a card already proven to belong to the user does not mark ownershipUnknown.
        let mut proven_owned = json!({"cards":[{"processes":[{"pid":400,"isOwn":true},{"pid":401,"name":"python"}]}]});
        scope_state(&mut proven_owned, &json!({"scope":"mine"}), "user-process", "me");
        assert_eq!(proven_owned["total"], 1);
        assert_eq!(proven_owned["ownershipUnknown"], false);
        assert_eq!(proven_owned["partial"], false);
    }

    #[tokio::test]
    async fn disabling_gpu_monitoring_preserves_confirmed_non_slurm_gpu_state() {
        let executor = Fake::new();
        let monitor = Monitor::new(
            json!({"id":"non-slurm","username":"research_user_long","gpu":{"enabled":true,"intervalSec":5}}),
            executor.clone(),
            Arc::new(|_, _| {}),
        );
        monitor.refresh_gpu().await;
        let before = monitor.gpu.lock().await.clone();
        assert_eq!(before["availability"], "available");
        assert_eq!(before["total"], 1);
        assert!(before["lastUpdated"].is_u64());
        monitor
            .update_gpu(json!({"enabled":false,"intervalSec":5}))
            .await
            .unwrap();
        let after = monitor.gpu.lock().await.clone();
        assert_eq!(after["availability"], "available");
        assert_eq!(after["total"], 1);
        assert_eq!(after["cards"], before["cards"]);
        assert_eq!(after["lastUpdated"], before["lastUpdated"]);
        assert_eq!(after["scopeMode"], before["scopeMode"]);
        assert_eq!(after["effectiveScope"], before["effectiveScope"]);
        assert!(after["nextPollAt"].is_null());
        assert_eq!(after["initialConfirming"], false);
        assert_eq!(after["status"], "ready");
    }

    #[tokio::test]
    async fn job_probing_preserves_completed_siblings_on_timeout_and_rotates_cursor() {
        struct SelectiveSlow {
            timeout_job: Mutex<String>,
            hang_entire_batch: AtomicBool,
            started: Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl Executor for SelectiveSlow {
            async fn exec(
                &self,
                command: &str,
                _timeout: Duration,
                _max_output: usize,
            ) -> Result<CommandOutput, String> {
                if command.starts_with("squeue -h") {
                    return Ok(CommandOutput {
                        stdout: "1|j1|1|n1\n2|j2|1|n2\n3|j3|1|n3\n4|j4|1|n4\n".into(),
                        stderr: String::new(),
                        exit_code: Some(0),
                    });
                }
                self.started.lock().await.push(command.to_owned());
                if self.hang_entire_batch.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                let slow_id = self.timeout_job.lock().await.clone();
                if command.starts_with("# Lion job gpu batch v1\n") {
                    let nonce = re(r"__LION_JOB_([0-9a-fA-F]+)_START__")
                        .captures(command)
                        .map(|c| c[1].to_owned())
                        .unwrap();
                    let job_re = re(r#"\( run_job ([1-9][0-9_+]*) (\d+) >"\$d/(\d+)\.out""#);
                    let mut combined = String::new();
                    for cap in job_re.captures_iter(command) {
                        let job_id = &cap[1];
                        let idx = &cap[3];
                        if !slow_id.is_empty() && job_id == slow_id {
                            combined.push_str(&format!(
                                "__LION_JOB_{nonce}_START__ {idx}\n\n__LION_JOB_{nonce}_ERR__ {idx}\n\n__LION_JOB_{nonce}_END__ {idx} 124\n"
                            ));
                        } else {
                            let body = summary(true, false);
                            combined.push_str(&format!(
                                "__LION_JOB_{nonce}_START__ {idx}\n{body}\n__LION_JOB_{nonce}_ERR__ {idx}\n\n__LION_JOB_{nonce}_END__ {idx} 0\n"
                            ));
                        }
                    }
                    return Ok(CommandOutput {
                        stdout: combined,
                        stderr: String::new(),
                        exit_code: Some(0),
                    });
                }
                Ok(CommandOutput {
                    stdout: summary(true, false),
                    stderr: String::new(),
                    exit_code: Some(0),
                })
            }
        }
        let exec = Arc::new(SelectiveSlow {
            timeout_job: Mutex::new("1".into()),
            hang_entire_batch: AtomicBool::new(false),
            started: Mutex::new(Vec::new()),
        });
        let monitor = Monitor::new(
            json!({"id":"cluster","username":"me","gpu":{"scope":"mine"}}),
            exec.clone(),
            Arc::new(|_, _| {}),
        );
        *monitor.running.lock().await = Some((
            now(),
            vec![
                json!({"id":"1","nodes":1}),
                json!({"id":"2","nodes":1}),
                json!({"id":"3","nodes":1}),
                json!({"id":"4","nodes":1}),
            ],
        ));
        // Job 1 times out (rc=124) inside the single batch while sibling jobs 2, 3, 4 succeed.
        let sample = monitor
            .job_summary_until(
                "me",
                &json!({"scope":"mine"}),
                &Value::Null,
                0,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(exec.started.lock().await.len(), 1);
        assert_eq!(sample["partial"], true);
        assert_eq!(sample["probedJobCount"], 3);
        assert_eq!(sample["totalJobCount"], 4);
        assert_eq!(sample["cards"].as_array().unwrap().len(), 24);
        // Cursor rotated forward past completed jobs so the next cycle does not starve later jobs.
        let next_cursor = monitor.job_probe_cursor.load(Ordering::Relaxed);
        assert_ne!(next_cursor, 0);

        // SSH-level batch timeout also rotates the cursor cleanly.
        exec.hang_entire_batch.store(true, Ordering::SeqCst);
        let timed_out = monitor
            .job_summary_until(
                "me",
                &json!({"scope":"mine"}),
                &Value::Null,
                0,
                tokio::time::Instant::now() + Duration::from_millis(80),
            )
            .await
            .unwrap();
        assert_eq!(timed_out["partial"], true);
        assert_eq!(timed_out["probedJobCount"], 0);
        assert_ne!(monitor.job_probe_cursor.load(Ordering::Relaxed), next_cursor);

        // Next cycle succeeds cleanly and resets cursor to 0.
        exec.hang_entire_batch.store(false, Ordering::SeqCst);
        *exec.timeout_job.lock().await = String::new();
        exec.started.lock().await.clear();
        let full = monitor
            .job_summary_until(
                "me",
                &json!({"scope":"mine"}),
                &Value::Null,
                0,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(exec.started.lock().await.len(), 1);
        assert_eq!(full["partial"], false);
        assert_eq!(full["probedJobCount"], 4);
        assert_eq!(monitor.job_probe_cursor.load(Ordering::Relaxed), 0);
    }
    #[tokio::test]
    async fn job_gpu_poll_uses_own_jobs_and_never_queries_node_pids() {
        let (m, exec) = harness().await;
        *m.running.lock().await = Some((
            now(),
            vec![
                json!({"id":"7","nodes":2,"nodeList":"n[01-02]"}),
                json!({"id":"8","nodes":1}),
            ],
        ));
        exec.commands.lock().await.clear();
        m.set_gpu_scope("mine", json!({"scope":"mine"})).await.unwrap();
        assert!(exec.commands.lock().await.is_empty());
        m.refresh_gpu().await;
        let g = m.gpu.lock().await.clone();
        assert_eq!(g["total"], 24);
        assert_eq!(g["jobCount"], 2);
        assert_eq!(g["jobGpuStatus"], "ready");
        let cmds = exec.commands.lock().await.clone();
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].starts_with("# Lion job gpu batch v1\n"));
        assert!(cmds[0].contains("run_job 7 2"));
        assert!(cmds[0].contains("run_job 8 1"));
        *m.running.lock().await = Some((now() - 16000, vec![json!({"id":"8"})]));
        m.refresh_gpu().await;
        assert_eq!(m.gpu.lock().await["jobGpuStatus"], "no-running-jobs");
        assert_eq!(
            exec.commands.lock().await.last().unwrap(),
            "squeue -h -u research_user_long -t R -o '%i|%j|%D|%N'"
        );
    }
    #[tokio::test]
    async fn cached_scope_keeps_real_scheduler_deadline_and_command_count() {
        for slurm in [false, true] {
            let exec = Fake::new();
            let m = Monitor::new(
                json!({"id":"cache","host":"gpu01","username":"me",
                    "gpu":{"scope":"mine","intervalSec":2,"stableSamples":1}}),
                exec.clone(),
                Arc::new(|_, _| {}),
            );
            if slurm {
                m.refresh_slurm().await;
                *m.running.lock().await = Some((
                    now(),
                    vec![
                        json!({"id":"8","nodes":1,"nodeList":"gpu02","gpuIndices":[0]}),
                        json!({"id":"9","nodes":1,"nodeList":"gpu01","gpuIndices":[0]}),
                    ],
                ));
            }
            let worker = tokio::spawn(m.clone().run_loop("gpu"));
            let wait_ready = |min_updated: u64| {
                let m = m.clone();
                async move {
                    tokio::time::timeout(Duration::from_secs(4), async {
                        loop {
                            let g = m.gpu.lock().await.clone();
                            if g["status"] == "ready"
                                && g["nextPollAt"].is_u64()
                                && g["lastUpdated"].as_u64().is_some_and(|t| t >= min_updated)
                            {
                                return g;
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap()
                }
            };
            let before = wait_ready(0).await;
            assert_eq!(before["effectiveScope"], "all");
            assert_eq!(before["total"], 1);
            let calls = exec.commands.lock().await.len();
            let options = json!({"scope":"mine","intervalSec":2,"stableSamples":1});
            tokio::time::sleep(Duration::from_millis(250)).await;
            m.set_gpu_scope("mine", options.clone()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            let after = m.gpu.lock().await.clone();
            assert_eq!(after["effectiveScope"], "mine");
            assert_eq!(after["lastUpdated"], before["lastUpdated"]);
            assert_eq!(after["nextPollAt"], before["nextPollAt"]);
            assert_eq!(exec.commands.lock().await.len(), calls);
            if slurm {
                assert_eq!(after["cards"][0]["jobId"], "9");
                assert_eq!(
                    after["cards"][0]["stableCount"],
                    before["cards"][0]["stableCount"]
                );
            } else {
                assert_eq!(after["total"], 0);
            }
            if slurm {
                m.refresh_slurm().await;
                let g = m.gpu.lock().await;
                assert_eq!(g["total"], 0);
                assert_eq!(g["nextPollAt"], before["nextPollAt"]);
                assert_eq!(g["lastUpdated"], before["lastUpdated"]);
            }
            let calls = exec.commands.lock().await.len();
            // Allow the original timer to expire naturally.
            let next = wait_ready(before["nextPollAt"].as_u64().unwrap()).await;
            assert!(
                next["lastUpdated"].as_u64().unwrap() >= before["nextPollAt"].as_u64().unwrap()
            );
            assert!(exec.commands.lock().await.len() > calls);
            assert_eq!(next["effectiveScope"], "mine");
            let calls = exec.commands.lock().await.len();
            m.set_gpu_scope(
                "all",
                json!({"scope":"all","intervalSec":2,"stableSamples":1}),
            )
            .await
            .unwrap();
            let all = wait_ready(0).await;
            assert_eq!(all["effectiveScope"], "all");
            assert_eq!(all["total"], 1);
            assert!(exec.commands.lock().await[calls..]
                .iter()
                .any(|cmd| cmd == GPU_QUERY));
            assert!(
                all["nextPollAt"].as_u64().unwrap() >= all["lastUpdated"].as_u64().unwrap() + 2000
            );
            m.stop().await;
            worker.await.unwrap();
        }
    }

    #[tokio::test]
    async fn cached_switch_during_node_poll_does_not_restart_or_publish_all() {
        let (m, exec) = harness().await;
        m.refresh_gpu().await;
        exec.commands.lock().await.clear();
        exec.pause.store(true, Ordering::SeqCst);
        let probe = tokio::spawn({
            let m = m.clone();
            async move { m.refresh_gpu().await }
        });
        tokio::time::timeout(Duration::from_secs(2), exec.entered.notified())
            .await
            .unwrap();
        m.set_gpu_scope("mine", json!({"scope":"mine"}))
            .await
            .unwrap();
        exec.resume.notify_one();
        tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .unwrap()
            .unwrap();
        let g = m.gpu.lock().await;
        assert_eq!(g["scopeMode"], "slurm-job");
        assert_eq!(g["status"], "ready");
        assert!(g["nextPollAt"].is_u64());
        let commands = exec.commands.lock().await;
        assert_eq!(
            commands.iter().filter(|s| s.as_str() == GPU_QUERY).count(),
            1
        );
        assert!(!commands.iter().any(|s| s.contains("srun")));
    }

    #[tokio::test]
    async fn gpu_slurm_in_either_order() {
        for first in [true, false] {
            let exec = Fake::new();
            exec.absent.store(true, Ordering::SeqCst);
            let m = Monitor::new(
                json!({"id":"x","username":"nobody","gpu":{}}),
                exec.clone(),
                Arc::new(|_, _| {}),
            );
            if first {
                m.refresh_slurm().await;
                m.refresh_gpu().await
            } else {
                m.refresh_gpu().await;
                m.refresh_slurm().await;
                assert!(m.gpu.lock().await["nextPollAt"].as_u64().unwrap() <= now());
                m.refresh_gpu().await
            }
            let g = m.gpu.lock().await.clone();
            assert_eq!(g["autoSwitchedToMine"], true);
            assert_eq!(g["jobGpuStatus"], "no-running-jobs");
            assert!(!exec
                .commands
                .lock()
                .await
                .iter()
                .any(|s| s.starts_with("srun")));
            m.set_gpu_scope("all", json!({"scope":"all"})).await.unwrap();
            assert_eq!(m.gpu.lock().await["effectiveScope"], "all");
        }
    }
    #[test]
    fn scoped_jobs_and_ownership() {
        let jobs = json!([{"id":"1","nodes":2,"nodeList":"gpu[01-02]"},{"id":"2","nodes":1,"nodeList":"gpu03"}]);
        let probes = job_probes(jobs.as_array().unwrap()).unwrap();
        assert_eq!(probes.len(), 2);
        assert_eq!(
            probes[0].command,
            "srun --jobid=1 --overlap -N2 -n2 --ntasks-per-node=1 --label /usr/bin/env nvidia-smi"
        );
        assert_eq!(
            probes[1].command,
            "srun --jobid=2 --overlap -N1 -n1 --ntasks-per-node=1 --label /usr/bin/env nvidia-smi"
        );
        assert!(job_nodes("node;id,abc", 2).is_none());
        assert!(job_probes(&[json!({"id":"1_[1-4]"})]).is_err());

        // Interleaved --label output for 2-node job (including zero-padded rank and empty line).
        let base = summary(true, false);
        let mut interleaved = String::from("00:\n01:\n");
        for line in base.lines() {
            interleaved.push_str(&format!("00: {line}\n"));
            interleaved.push_str(&format!("01: {line}\n"));
        }
        let (rows, ps, incomplete) = job_rows(&probes[0], "me", &interleaved, "", true).unwrap();
        assert!(!incomplete);
        assert_eq!(rows.len(), 16);
        assert_eq!(rows[0]["uuid"], "job-1-r0-GPU-0");
        assert_eq!(rows[0]["nodeName"], "gpu01");
        assert_eq!(rows[8]["uuid"], "job-1-r1-GPU-0");
        assert_eq!(rows[8]["nodeName"], "gpu02");
        assert_eq!(rows[0]["uuid"], ps[0]["uuid"]);
        assert_eq!(ps[0]["canStop"], false);
        assert_eq!(ps[0]["isOwn"], true);
        let uuids: HashSet<_> = rows.iter().map(|r| r["uuid"].clone()).collect();
        assert_eq!(uuids.len(), 16);

        // Single-node job with --label output maps nodeName and unique UUID.
        let labeled_single: String = base.lines().map(|l| format!("0: {l}\n")).collect();
        let (single_rows, _, single_incomplete) =
            job_rows(&probes[1], "me", &labeled_single, "", true).unwrap();
        assert!(!single_incomplete);
        assert_eq!(single_rows.len(), 8);
        assert_eq!(single_rows[0]["uuid"], "job-2-gpu03-GPU-0");
        assert_eq!(single_rows[0]["nodeName"], "gpu03");

        // Fallback unlabelled output parses as rank 0 (complete for K=1, incomplete for K=2).
        let (fb_rows, _, fb_inc) = job_rows(&probes[1], "me", &base, "", true).unwrap();
        assert!(!fb_inc);
        assert_eq!(fb_rows.len(), 8);
        let (fb2_rows, _, fb2_inc) = job_rows(&probes[0], "me", &base, "", true).unwrap();
        assert!(fb2_inc);
        assert_eq!(fb2_rows.len(), 8);

        // Partial-rank failure preserves rank 0 GPUs while marking incomplete=true.
        let partial_out = format!("{labeled_single}1: Failed to initialize NVML\n");
        let (p_rows, _, p_inc) = job_rows(&probes[0], "me", &partial_out, "", false).unwrap();
        assert!(p_inc);
        assert_eq!(p_rows.len(), 8);
        assert_eq!(p_rows[0]["nodeName"], "gpu01");

        // Missing rank (only rank 0 responded on a 2-node job) preserves rank 0 and marks incomplete.
        let (m_rows, _, m_inc) = job_rows(&probes[0], "me", &labeled_single, "", true).unwrap();
        assert!(m_inc);
        assert_eq!(m_rows.len(), 8);

        // Per-rank CPU-only output succeeds with 0 GPUs without failing other ranks.
        let mixed_out = format!("{labeled_single}1: No devices were found\n");
        let (mix_rows, _, mix_inc) = job_rows(&probes[0], "me", &mixed_out, "", false).unwrap();
        assert!(!mix_inc);
        assert_eq!(mix_rows.len(), 8);

        // Unexpandable multi-node hostlist falls back to node-<rank>.
        let fallback_probe =
            job_probes(&[json!({"id":"5","nodes":2,"nodeList":"unparsed;list"})]).unwrap();
        let (fn_rows, _, fn_inc) =
            job_rows(&fallback_probe[0], "me", &interleaved, "", true).unwrap();
        assert!(!fn_inc);
        assert_eq!(fn_rows[0]["nodeName"], "node-0");
        assert_eq!(fn_rows[8]["nodeName"], "node-1");

        let mut g = json!({"cards":[{"processes":[{"isOwn":true}]},{"processes":[{"username":"me"}],"idle":true},{"processes":[{"username":"someone"}]}]});
        scope_state(&mut g, &json!({"scope":"mine"}), "user-process", "me");
        assert_eq!(g["total"], 2);
        assert_eq!(g["idleCount"], 1);
    }

    #[test]
    fn slurm_query_timeout_tracks_refresh_interval_minus_five_seconds() {
        assert_eq!(SLURM_INTERVAL_SEC, 30);
        assert_eq!(slurm_query_timeout(SLURM_INTERVAL_SEC), Duration::from_secs(25));
        assert_eq!(slurm_query_timeout(60), Duration::from_secs(55));
        assert_eq!(slurm_query_timeout(10), Duration::from_secs(5));
        assert_eq!(slurm_query_timeout(3), Duration::from_secs(5));
        assert_eq!(command_timeout(SQUEUE_COMMAND, false), Duration::from_secs(25));
        assert_eq!(command_timeout(SQUEUE_GPU_COMMAND, false), Duration::from_secs(25));
        assert_eq!(
            command_timeout("squeue -h -u tester -t R -o '%i|%j|%D|%N'", false),
            Duration::from_secs(25)
        );
        assert_eq!(
            command_timeout(
                "srun --jobid=4201 --overlap -N2 -n2 --ntasks-per-node=1 --label /usr/bin/env nvidia-smi",
                false
            ),
            Duration::from_secs(25)
        );
        assert_eq!(command_timeout(GPU_QUERY, false), Duration::from_secs(8));
        assert_eq!(command_timeout("# Lion storage scan", true), Duration::from_secs(120));
    }
    #[tokio::test]
    async fn initializing_scope_never_waits_for_remote_queries() {
        let executor = Fake::new();
        let monitor = Monitor::new(
            json!({"id":"fixture","username":"research_user_long","gpu":{}}),
            executor.clone(),
            Arc::new(|_, _| {}),
        );
        monitor.initialize_slurm_scope("all").await.unwrap();
        assert_eq!(monitor.slurm.lock().await["scope"], "all");
        assert_eq!(monitor.slurm.lock().await["availability"], "unknown");
        assert!(executor.commands.lock().await.is_empty());
        assert!(monitor.initialize_slurm_scope("invalid").await.is_err());
        monitor.refresh_slurm().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.commands.lock().await.len() < 2 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(executor.commands.lock().await.as_slice(), &[SQUEUE_COMMAND, SQUEUE_GPU_COMMAND]);
    }
    #[tokio::test]
    async fn slurm_scope_change_retains_capability_but_clears_old_scope_results() {
        let (monitor, executor) = harness().await;
        let previous = monitor.slurm.lock().await.clone();
        let previous_commands = executor.commands.lock().await.len();
        assert_eq!(previous["availability"], "available");
        assert!(!previous["jobs"].as_array().unwrap().is_empty());
        assert!(previous["lastUpdated"].is_u64());

        monitor.initialize_slurm_scope("all").await.unwrap();

        let state = monitor.slurm.lock().await;
        assert_eq!(state["scope"], "all");
        assert_eq!(state["availability"], "available");
        assert_eq!(state["status"], "loading");
        assert_eq!(state["jobs"], json!([]));
        assert!(state["lastUpdated"].is_null());
        assert!(state["nextPollAt"].is_null());
        assert_eq!(executor.commands.lock().await.len(), previous_commands);
    }
    #[tokio::test]
    async fn slurm_response_waiting_for_state_lock_cannot_overwrite_new_scope() {
        use std::future::Future;
        use std::task::{Context, Waker};

        let (monitor, executor) = harness().await;
        let command_guard = executor.commands.lock().await;
        let mut query = Box::pin(monitor.refresh_slurm());
        let mut context = Context::from_waker(Waker::noop());
        // Start the old-scope query and pause it at the executor's command log.
        assert!(query.as_mut().poll(&mut context).is_pending());
        let state_guard = monitor.slurm.lock().await;
        assert_eq!(state_guard["status"], "loading");

        // Queue the scope change first, then let the old response reach the
        // state lock while its original epoch is still current.
        let mut change_scope = Box::pin(monitor.initialize_slurm_scope("all"));
        assert!(change_scope.as_mut().poll(&mut context).is_pending());
        drop(command_guard);
        assert!(query.as_mut().poll(&mut context).is_pending());
        drop(state_guard);
        change_scope.await.unwrap();
        query.await;

        let state = monitor.slurm.lock().await;
        assert_eq!(state["scope"], "all");
        assert_eq!(state["availability"], "available");
        assert_eq!(state["status"], "loading");
        assert_eq!(state["jobs"], json!([]));
        assert!(state["lastUpdated"].is_null());
    }
    #[tokio::test]
    async fn cancellation_requires_one_use_confirmation_and_rechecks_uid() {
        let (monitor, executor) = harness().await;
        let preview = monitor
            .action("prepare-job-cancel", &[json!("4201")])
            .await
            .unwrap();
        assert_eq!(preview["owner"], "research_user_long");
        monitor
            .action("cancel-job", &[json!("4201"), preview["token"].clone()])
            .await
            .unwrap();
        assert!(monitor
            .action("cancel-job", &[json!("4201"), preview["token"].clone()])
            .await
            .is_err());
        assert_eq!(
            executor
                .commands
                .lock()
                .await
                .iter()
                .filter(|v| *v == "scancel 4201")
                .count(),
            1
        );
        let preview = monitor
            .action("prepare-job-cancel", &[json!("4201")])
            .await
            .unwrap();
        *executor.uid.lock().await = "2001".into();
        assert!(monitor
            .action("cancel-job", &[json!("4201"), preview["token"].clone()])
            .await
            .is_err());
        assert_eq!(
            executor
                .commands
                .lock()
                .await
                .iter()
                .filter(|v| *v == "scancel 4201")
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn cancellation_failure_never_retries_or_reuses_token() {
        let (monitor, executor) = harness().await;
        executor.fail_cancel.store(true, Ordering::SeqCst);
        let preview = monitor
            .action("prepare-job-cancel", &[json!("4201")])
            .await
            .unwrap();
        for _ in 0..2 {
            assert!(monitor
                .action("cancel-job", &[json!("4201"), preview["token"].clone()])
                .await
                .is_err());
        }
        assert_eq!(
            executor
                .commands
                .lock()
                .await
                .iter()
                .filter(|v| *v == "scancel 4201")
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn stale_foreign_and_stopped_connections_cannot_cancel() {
        let (monitor, executor) = harness().await;
        assert!(monitor
            .action("prepare-job-cancel", &[json!("9999")])
            .await
            .is_err());
        monitor.slurm.lock().await["lastUpdated"] = json!(now().saturating_sub(90_001));
        assert!(monitor
            .action("prepare-job-cancel", &[json!("4201")])
            .await
            .is_err());
        monitor.refresh_slurm().await;
        monitor.slurm.lock().await["jobs"][0]["cluster"] = json!("foreign");
        assert!(monitor
            .action("prepare-job-cancel", &[json!("4201")])
            .await
            .is_err());
        monitor.refresh_slurm().await;
        let preview = monitor
            .action("prepare-job-cancel", &[json!("4201")])
            .await
            .unwrap();
        monitor.stop().await;
        assert!(monitor
            .action("cancel-job", &[json!("4201"), preview["token"].clone()])
            .await
            .is_err());
        assert!(!executor
            .commands
            .lock()
            .await
            .iter()
            .any(|v| v.starts_with("scancel")));
    }
    #[tokio::test]
    async fn tmp_cleanup_has_separate_expiring_one_use_confirmation() {
        let (monitor, executor) = harness().await;
        let preview = monitor.action("prepare-tmp-cleanup", &[]).await.unwrap();
        assert_eq!(preview["uid"], 1001);
        assert!(monitor
            .action("cancel-job", &[json!("4201"), preview["token"].clone()])
            .await
            .is_err());
        let preview = monitor.action("prepare-tmp-cleanup", &[]).await.unwrap();
        let result = monitor
            .action("cleanup-tmp", &[preview["token"].clone()])
            .await
            .unwrap();
        assert_eq!(result["deletedCount"], 2);
        assert!(monitor
            .action("cleanup-tmp", &[preview["token"].clone()])
            .await
            .is_err());
        assert_eq!(
            executor
                .commands
                .lock()
                .await
                .iter()
                .filter(|v| v.starts_with("# Lion tmp cleanup"))
                .count(),
            1
        );
        let preview = monitor.action("prepare-tmp-cleanup", &[]).await.unwrap();
        monitor
            .tokens
            .lock()
            .await
            .get_mut(preview["token"].as_str().unwrap())
            .unwrap()
            .expires = now() - 1;
        assert!(monitor
            .action("cleanup-tmp", &[preview["token"].clone()])
            .await
            .is_err());
    }

    #[tokio::test]
    async fn slurm_without_login_node_gpus_always_auto_switches_even_when_persisted_all() {
        // Unprobed node (Null or blank unknown) must not be treated as no-GPU.
        assert!(!has_no_node_gpu(&Value::Null));
        assert!(!has_no_node_gpu(&blank_gpu(&json!({"scope":"all"}))));
        assert_eq!(
            gpu_scope(&json!({"scope":"all"}), true, &Value::Null, false),
            "node"
        );
        assert_eq!(
            gpu_scope(
                &json!({"scope":"all"}),
                true,
                &blank_gpu(&json!({"scope":"all"})),
                false
            ),
            "node"
        );

        struct NoGpuNodeExecutor {
            gpu_error: &'static str,
        }
        #[async_trait::async_trait]
        impl Executor for NoGpuNodeExecutor {
            async fn exec(
                &self,
                command: &str,
                _timeout: Duration,
                _max_output: usize,
            ) -> Result<CommandOutput, String> {
                if command == GPU_QUERY || command == SUMMARY_QUERY {
                    return Ok(CommandOutput {
                        stdout: String::new(),
                        stderr: self.gpu_error.into(),
                        exit_code: Some(127),
                    });
                }
                if command.starts_with("squeue -h") {
                    return Ok(CommandOutput {
                        stdout: String::new(),
                        stderr: String::new(),
                        exit_code: Some(0),
                    });
                }
                if command.starts_with("squeue") {
                    return Ok(CommandOutput {
                        stdout: queue(),
                        stderr: String::new(),
                        exit_code: Some(0),
                    });
                }
                Err(format!("Unexpected command: {command}"))
            }
        }

        for gpu_error in [
            "No devices were found\n",
            "bash: nvidia-smi: command not found\n",
        ] {
            for slurm_first in [true, false] {
                let exec = Arc::new(NoGpuNodeExecutor { gpu_error });
                // Simulate an existing profiles.json where scope was previously saved as "all".
                let m = Monitor::new(
                    json!({"id":"leonardo","username":"nobody","gpu":{"scope":"all","enabled":true,"intervalSec":5}}),
                    exec,
                    Arc::new(|_, _| {}),
                );
                if slurm_first {
                    m.refresh_slurm().await;
                    m.refresh_gpu().await;
                } else {
                    m.refresh_gpu().await;
                    m.refresh_slurm().await;
                    assert!(m.gpu.lock().await["nextPollAt"].as_u64().unwrap() <= now());
                    m.refresh_gpu().await;
                }
                let g = m.gpu.lock().await.clone();
                assert_eq!(g["scopeMode"], "slurm-job");
                assert_eq!(g["effectiveScope"], "mine");
                assert_eq!(g["autoSwitchedToMine"], true);
                assert_eq!(g["jobGpuStatus"], "no-running-jobs");
                assert!(m.slurm_without_node_gpu().await);

                // Updating intervalSec with persisted scope:"all" must not flip out of slurm-job.
                m.update_gpu(json!({"scope":"all","enabled":true,"intervalSec":10}))
                    .await
                    .unwrap();
                assert_eq!(m.gpu.lock().await["scopeMode"], "slurm-job");
                assert_eq!(m.gpu.lock().await["effectiveScope"], "mine");

                // Clicking 全部 in-session applies temporary override; clicking 个人 clears it.
                m.set_gpu_scope(
                    "all",
                    json!({"scope":"auto","enabled":true,"intervalSec":10}),
                )
                .await
                .unwrap();
                assert_eq!(m.gpu.lock().await["scopeMode"], "node");
                assert_eq!(m.gpu.lock().await["effectiveScope"], "all");
                m.refresh_gpu().await;
                let empty = m.gpu.lock().await.clone();
                assert_eq!(empty["status"], "ready");
                assert_eq!(empty["total"], 0);
                assert_eq!(empty["idleCount"], 0);
                assert!(empty["error"].is_null());
                assert_eq!(empty["nextPollAt"].as_u64().unwrap() - empty["lastUpdated"].as_u64().unwrap(), 10000);

                m.set_gpu_scope(
                    "mine",
                    json!({"scope":"mine","enabled":true,"intervalSec":10}),
                )
                .await
                .unwrap();
                assert_eq!(m.gpu.lock().await["scopeMode"], "slurm-job");
                assert_eq!(m.gpu.lock().await["effectiveScope"], "mine");
                assert!(m.gpu.lock().await["nextPollAt"].as_u64().unwrap() <= now());
            }
        }

        // When enabled == false and poll_slurm finishes after node GPU check, UI still jumps to mine.
        let exec = Arc::new(NoGpuNodeExecutor {
            gpu_error: "bash: nvidia-smi: command not found\n",
        });
        let m = Monitor::new(
            json!({"id":"leonardo-paused","username":"nobody","gpu":{"scope":"all","enabled":false,"intervalSec":5}}),
            exec,
            Arc::new(|_, _| {}),
        );
        m.refresh_gpu().await;
        assert_eq!(m.gpu.lock().await["effectiveScope"], "all");
        m.refresh_slurm().await;
        let g = m.gpu.lock().await.clone();
        assert_eq!(g["scopeMode"], "slurm-job");
        assert_eq!(g["effectiveScope"], "mine");
        assert_eq!(g["autoSwitchedToMine"], true);
        assert_eq!(g["status"], "paused");
    }

    #[test]
    fn leonardo_verbatim_srun_env_output_and_cpu_only_env_errors() {
        let probes = job_probes(&[json!({
            "id": "620066",
            "name": "train",
            "nodes": 1,
            "nodeList": "lrdn0951"
        })])
        .unwrap();
        assert_eq!(
            probes[0].command,
            "srun --jobid=620066 --overlap -N1 -n1 --ntasks-per-node=1 --label /usr/bin/env nvidia-smi"
        );

        let leonardo_output = "\
0: Tue Dec 29 15:10:02 2026
0: +---------------------------------------------------------------------------------------+
0: | NVIDIA-SMI 535.274.02             Driver Version: 535.274.02   CUDA Version: 12.2     |
0: |-----------------------------------------+----------------------+----------------------+
0: | GPU  Name                 Persistence-M | Bus-Id        Disp.A | Volatile Uncorr. ECC |
0: | Fan  Temp   Perf          Pwr:Usage/Cap |         Memory-Usage | GPU-Util  Compute M. |
0: |                                         |                      |               MIG M. |
0: |=========================================+======================+======================|
0: |   0  NVIDIA A100-SXM-64GB           On  | 00000000:1D:00.0 Off |                    0 |
0: | N/A   34C    P0              59W / 470W |      0MiB / 65536MiB |      0%      Default |
0: |                                         |                      |             Disabled |
0: +-----------------------------------------+----------------------+----------------------+
0: |   1  NVIDIA A100-SXM-64GB           On  | 00000000:56:00.0 Off |                    0 |
0: | N/A   33C    P0              58W / 470W |      0MiB / 65536MiB |      0%      Default |
0: |                                         |                      |             Disabled |
0: +-----------------------------------------+----------------------+----------------------+
0: |   2  NVIDIA A100-SXM-64GB           On  | 00000000:8F:00.0 Off |                    0 |
0: | N/A   35C    P0              60W / 470W |      0MiB / 65536MiB |      0%      Default |
0: |                                         |                      |             Disabled |
0: +-----------------------------------------+----------------------+----------------------+
0: |   3  NVIDIA A100-SXM-64GB           On  | 00000000:C8:00.0 Off |                    0 |
0: | N/A   34C    P0              57W / 470W |      0MiB / 65536MiB |      0%      Default |
0: |                                         |                      |             Disabled |
0: +-----------------------------------------+----------------------+----------------------+
0:
0: +---------------------------------------------------------------------------------------+
0: | Processes:                                                                            |
0: |  GPU   GI   CI        PID   Type   Process name                            GPU Memory |
0: |        ID   ID                                                             Usage      |
0: |=======================================================================================|
0: |  No running processes found                                                           |
0: +---------------------------------------------------------------------------------------+
";
        let (rows, processes, incomplete) =
            job_rows(&probes[0], "user", leonardo_output, "", true).unwrap();
        assert!(!incomplete);
        assert_eq!(rows.len(), 4);
        assert!(processes.is_empty());
        assert_eq!(rows[0]["name"], "NVIDIA A100-SXM-64GB");
        assert_eq!(rows[0]["memoryUsedMiB"], 0.0);
        assert_eq!(rows[0]["memoryTotalMiB"], 65536.0);
        assert_eq!(rows[0]["utilization"], 0.0);
        assert_eq!(rows[0]["nodeName"], "lrdn0951");
        assert_eq!(rows[0]["uuid"], "job-620066-lrdn0951-GPU-0");
        assert_eq!(rows[3]["uuid"], "job-620066-lrdn0951-GPU-3");

        // CPU-only compute nodes where /usr/bin/env cannot find nvidia-smi must report 0 GPUs cleanly.
        for err in [
            "/usr/bin/env: 'nvidia-smi': No such file or directory\n",
            "/usr/bin/env: \u{2018}nvidia-smi\u{2019}: No such file or directory\n",
            "/usr/bin/env: nvidia-smi: No such file or directory\n",
            "env: nvidia-smi: No such file or directory\n",
        ] {
            assert!(is_cpu_only_output(err), "should classify as cpu-only: {err}");
            let (rows, procs, incomplete) =
                job_rows(&probes[0], "user", "", &format!("0: {err}"), false).unwrap();
            assert!(!incomplete);
            assert!(rows.is_empty());
            assert!(procs.is_empty());
        }
        assert!(!is_cpu_only_output("srun: fatal: Can not execute nvidia-smi"));
    }

    fn one_gpu_summary(util: u32, mem_used: u32) -> String {
        format!(
            "\
+---------------------------------------------------------------------------------------+
| NVIDIA-SMI 535.274.02             Driver Version: 535.274.02   CUDA Version: 12.2     |
|-----------------------------------------+----------------------+----------------------+
| GPU  Name                 Persistence-M | Bus-Id        Disp.A | Volatile Uncorr. ECC |
| Fan  Temp   Perf          Pwr:Usage/Cap |         Memory-Usage | GPU-Util  Compute M. |
|=========================================+======================+======================|
|   0  NVIDIA A100-SXM-64GB           On  | 00000000:1D:00.0 Off |                    0 |
| N/A   34C    P0              59W / 470W |   {mem_used:>4}MiB / 65536MiB |    {util:>3}%      Default |
+-----------------------------------------+----------------------+----------------------+
+---------------------------------------------------------------------------------------+
| Processes:                                                                            |
|  GPU   GI   CI        PID   Type   Process name                            GPU Memory |
|=======================================================================================|
|  No running processes found                                                           |
+---------------------------------------------------------------------------------------+
"
        )
    }

    #[tokio::test]
    async fn batch_job_probing_uses_single_exec_for_ten_jobs_in_order() {
        struct TenJobExecutor {
            exec_count: AtomicUsize,
            last_timeout: Mutex<Option<Duration>>,
        }
        #[async_trait::async_trait]
        impl Executor for TenJobExecutor {
            async fn exec(
                &self,
                command: &str,
                timeout: Duration,
                _max_output: usize,
            ) -> Result<CommandOutput, String> {
                self.exec_count.fetch_add(1, Ordering::SeqCst);
                *self.last_timeout.lock().await = Some(timeout);
                assert!(command.starts_with("# Lion job gpu batch v1\n"));
                let nonce = re(r"__LION_JOB_([0-9a-fA-F]+)_START__")
                    .captures(command)
                    .unwrap()[1]
                    .to_owned();
                let job_re = re(r#"\( run_job ([1-9][0-9_+]*) (\d+) >"\$d/(\d+)\.out""#);
                let mut stdout = String::new();
                for cap in job_re.captures_iter(command) {
                    let job_id: u32 = cap[1].parse().unwrap();
                    let idx = &cap[3];
                    let body: String = one_gpu_summary(job_id % 100, job_id * 10)
                        .lines()
                        .map(|line| format!("0: {line}\n"))
                        .collect();
                    stdout.push_str(&format!(
                        "__LION_JOB_{nonce}_START__ {idx}\n{body}\n__LION_JOB_{nonce}_ERR__ {idx}\n\n__LION_JOB_{nonce}_END__ {idx} 0\n"
                    ));
                }
                Ok(CommandOutput {
                    stdout,
                    stderr: String::new(),
                    exit_code: Some(0),
                })
            }
        }
        let exec = Arc::new(TenJobExecutor {
            exec_count: AtomicUsize::new(0),
            last_timeout: Mutex::new(None),
        });
        let monitor = Monitor::new(
            json!({"id":"leonardo","username":"me","gpu":{"scope":"mine"}}),
            exec.clone(),
            Arc::new(|_, _| {}),
        );
        let jobs: Vec<Value> = (101..=110)
            .map(|id| json!({"id": id.to_string(), "name": format!("job-{id}"), "nodes": 1, "nodeList": format!("lrdn{id:04}")}))
            .collect();
        *monitor.running.lock().await = Some((now(), jobs));
        let sample = monitor
            .job_summary("me", &json!({"scope":"mine"}), &Value::Null, 0)
            .await
            .unwrap();
        assert_eq!(exec.exec_count.load(Ordering::SeqCst), 1);
        assert_eq!(sample["probedJobCount"], 10);
        assert_eq!(sample["totalJobCount"], 10);
        assert_eq!(sample["partial"], false);
        assert_eq!(sample["jobGpuStatus"], "ready");
        let cards = sample["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 10);
        let ids: Vec<&str> = cards.iter().map(|c| c["jobId"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            vec!["101", "102", "103", "104", "105", "106", "107", "108", "109", "110"]
        );
        // 10 jobs = 2 waves of 6 -> 2 * 15 + 10 = 40s batch timeout.
        assert!(exec.last_timeout.lock().await.unwrap() >= Duration::from_secs(35));
    }

    #[tokio::test]
    async fn batch_job_probing_preserves_succeeded_and_cpu_only_jobs_on_partial_failures() {
        struct MixedBatchExecutor {
            exec_count: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl Executor for MixedBatchExecutor {
            async fn exec(
                &self,
                command: &str,
                _timeout: Duration,
                _max_output: usize,
            ) -> Result<CommandOutput, String> {
                self.exec_count.fetch_add(1, Ordering::SeqCst);
                let nonce = re(r"__LION_JOB_([0-9a-fA-F]+)_START__")
                    .captures(command)
                    .unwrap()[1]
                    .to_owned();
                let job_re = re(r#"\( run_job ([1-9][0-9_+]*) (\d+) >"\$d/(\d+)\.out""#);
                let mut stdout = String::new();
                for cap in job_re.captures_iter(command) {
                    let job_id = &cap[1];
                    let idx = &cap[3];
                    let (out, err, rc) = match job_id {
                        "1" => {
                            let body = one_gpu_summary(42, 1024);
                            let mut interleaved = String::new();
                            for line in body.lines() {
                                interleaved.push_str(&format!("0: {line}\n1: {line}\n"));
                            }
                            (interleaved, String::new(), 0)
                        }
                        "2" => (
                            String::new(),
                            "0: /usr/bin/env: 'nvidia-smi': No such file or directory\n".into(),
                            127,
                        ),
                        "3" => (String::new(), String::new(), 124),
                        "4" => (
                            String::new(),
                            "srun: error: Unable to create step for job 4\n".into(),
                            1,
                        ),
                        "5" => {
                            let body: String = one_gpu_summary(90, 4096)
                                .lines()
                                .map(|line| format!("0: {line}\n"))
                                .collect();
                            (body, String::new(), 0)
                        }
                        _ => unreachable!(),
                    };
                    stdout.push_str(&format!(
                        "__LION_JOB_{nonce}_START__ {idx}\n{out}\n__LION_JOB_{nonce}_ERR__ {idx}\n{err}\n__LION_JOB_{nonce}_END__ {idx} {rc}\n"
                    ));
                }
                Ok(CommandOutput {
                    stdout,
                    stderr: String::new(),
                    exit_code: Some(0),
                })
            }
        }
        let exec = Arc::new(MixedBatchExecutor {
            exec_count: AtomicUsize::new(0),
        });
        let monitor = Monitor::new(
            json!({"id":"mixed","username":"me","gpu":{"scope":"mine"}}),
            exec.clone(),
            Arc::new(|_, _| {}),
        );
        *monitor.running.lock().await = Some((
            now(),
            vec![
                json!({"id":"1","name":"multi","nodes":2,"nodeList":"gpu[01-02]"}),
                json!({"id":"2","name":"cpu","nodes":1,"nodeList":"cpu01"}),
                json!({"id":"3","name":"timeout","nodes":1,"nodeList":"gpu03"}),
                json!({"id":"4","name":"failed","nodes":1,"nodeList":"gpu04"}),
                json!({"id":"5","name":"ok","nodes":1,"nodeList":"gpu05"}),
            ],
        ));
        let sample = monitor
            .job_summary("me", &json!({"scope":"mine"}), &Value::Null, 0)
            .await
            .unwrap();
        assert_eq!(exec.exec_count.load(Ordering::SeqCst), 1);
        assert_eq!(sample["partial"], true);
        assert_eq!(sample["probedJobCount"], 3);
        assert_eq!(sample["totalJobCount"], 5);
        assert_eq!(sample["jobGpuStatus"], "error");
        assert_eq!(sample["status"], "ready");
        assert_eq!(sample["error"], "远程指令执行超时");
        let cards = sample["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0]["uuid"], "job-1-r0-GPU-0");
        assert_eq!(cards[0]["nodeName"], "gpu01");
        assert_eq!(cards[1]["uuid"], "job-1-r1-GPU-0");
        assert_eq!(cards[1]["nodeName"], "gpu02");
        assert_eq!(cards[2]["uuid"], "job-5-gpu05-GPU-0");
        assert_eq!(cards[2]["nodeName"], "gpu05");
    }

    #[test]
    fn batch_parser_handles_missing_newlines_and_spoofed_sentinels() {
        let nonce = "0123456789abcdef0123456789abcdef";
        let output = format!(
            "welcome banner noise\n\
__LION_JOB_{nonce}_START__ 0\n\
no-trailing-newline-stdout\n\
__LION_JOB_deadbeef_ERR__ 0\n\
__LION_JOB_deadbeef_END__ 0 0\n\
__LION_JOB_{nonce}_ERR__ 1\n\
__LION_JOB_{nonce}_END__ 0 0\n\
__LION_JOB_{nonce}_ERR__ 0\n\
no-trailing-newline-stderr\n\
__LION_JOB_{nonce}_END__ 0 7\n\
__LION_JOB_{nonce}_START__ 1\r\n\
line1\r\n\
line2\r\n\
\r\n\
__LION_JOB_{nonce}_ERR__ 1\r\n\
\r\n\
__LION_JOB_{nonce}_END__ 1 0\r\n"
        );
        let parsed = parse_job_batch_output(&output, nonce, 3);
        assert_eq!(parsed.len(), 3);
        let job0 = parsed[0].as_ref().unwrap();
        assert_eq!(
            job0.stdout,
            format!(
                "no-trailing-newline-stdout\n\
__LION_JOB_deadbeef_ERR__ 0\n\
__LION_JOB_deadbeef_END__ 0 0\n\
__LION_JOB_{nonce}_ERR__ 1\n\
__LION_JOB_{nonce}_END__ 0 0"
            )
        );
        assert_eq!(job0.stderr, "no-trailing-newline-stderr");
        assert_eq!(job0.exit_code, Some(7));
        let job1 = parsed[1].as_ref().unwrap();
        assert_eq!(job1.stdout, "line1\nline2\n");
        assert_eq!(job1.stderr, "");
        assert_eq!(job1.exit_code, Some(0));
        assert!(parsed[2].is_none());
    }

    #[test]
    fn build_job_batch_command_validates_inputs_and_executes_both_shell_branches() {
        let probes = job_probes(&[
            json!({"id":"101","nodes":1}),
            json!({"id":"102_3","nodes":2}),
            json!({"id":"103+1","nodes":1}),
            json!({"id":"104","nodes":1}),
            json!({"id":"105","nodes":1}),
            json!({"id":"106","nodes":1}),
            json!({"id":"107","nodes":1}),
            json!({"id":"108","nodes":1}),
        ])
        .unwrap();
        let nonce = "abcdef0123456789abcdef0123456789";
        // Reject invalid nonce, invalid job ID, invalid node count.
        assert!(build_job_batch_command(&probes, "not-hex!", 15).is_err());
        assert!(build_job_batch_command(&probes, "", 15).is_err());
        let mut bad_probe = probes[0].clone();
        bad_probe.id = "101; id".into();
        assert!(build_job_batch_command(&[bad_probe], nonce, 15).is_err());
        let mut bad_nodes = probes[0].clone();
        bad_nodes.node_count = 0;
        assert!(build_job_batch_command(&[bad_nodes], nonce, 15).is_err());
        let mut huge_nodes = probes[0].clone();
        huge_nodes.node_count = 4097;
        assert!(build_job_batch_command(&[huge_nodes], nonce, 15).is_err());

        let script = build_job_batch_command(&probes, nonce, 15).unwrap();
        assert!(script.starts_with("# Lion job gpu batch v1\n"));
        assert!(script.contains("trap 'rm -rf \"$d\"' EXIT INT TERM"));
        assert!(script.contains("timeout 15s srun --jobid=\"$1\""));
        assert_eq!(script.matches("\n  wait\n").count(), 2);

        // Execute the real generated script under sh/bash in BOTH mktemp-parallel and sequential fallback modes.
        let shell_bin = if cfg!(windows) {
            r"C:\Program Files\Git\bin\bash.exe"
        } else {
            "/bin/sh"
        };
        if !std::path::Path::new(shell_bin).is_file() {
            return;
        }
        let stub = r#"
timeout() { shift; "$@"; }
srun() {
  jobid=""
  for a in "$@"; do
    case "$a" in --jobid=*) jobid=${a#--jobid=} ;; esac
  done
  case "$jobid" in
    101) printf '0: job-101-no-newline' ;;
    102_3) printf '0: lineA\n1: lineB\n'; printf 'warn-no-newline' >&2; return 1 ;;
    103+1) printf 'err-only\n' >&2; return 124 ;;
    *) printf '0: ok-%s\n' "$jobid" ;;
  esac
}
"#;
        for fallback in [false, true] {
            let prefix = if fallback {
                format!("mktemp() {{ return 1; }}\n{stub}\n")
            } else {
                format!("{stub}\n")
            };
            let full_script = format!("{prefix}{script}");
            let mut child = std::process::Command::new(shell_bin)
                .args(if cfg!(windows) {
                    vec!["--noprofile", "--norc", "-s"]
                } else {
                    vec!["-s"]
                })
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(full_script.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "fallback={fallback} stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            let parsed = parse_job_batch_output(&stdout, nonce, probes.len());
            assert_eq!(parsed.len(), 8);
            assert_eq!(parsed[0].as_ref().unwrap().stdout, "0: job-101-no-newline");
            assert_eq!(parsed[0].as_ref().unwrap().exit_code, Some(0));
            assert_eq!(parsed[1].as_ref().unwrap().stdout, "0: lineA\n1: lineB\n");
            assert_eq!(parsed[1].as_ref().unwrap().stderr, "warn-no-newline");
            assert_eq!(parsed[1].as_ref().unwrap().exit_code, Some(1));
            assert_eq!(parsed[2].as_ref().unwrap().stdout, "");
            assert_eq!(parsed[2].as_ref().unwrap().stderr.trim(), "err-only");
            assert_eq!(parsed[2].as_ref().unwrap().exit_code, Some(124));
            for (i, id) in [(3, "104"), (4, "105"), (5, "106"), (6, "107"), (7, "108")] {
                let item = parsed[i].as_ref().unwrap();
                assert_eq!(item.stdout, format!("0: ok-{id}\n"));
                assert_eq!(item.exit_code, Some(0));
            }
        }
    }
}
