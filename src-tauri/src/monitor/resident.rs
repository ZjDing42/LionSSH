//! One bounded, pull-driven Slurm step per running allocation. No files,
//! background daemon or scheduler RPCs on compute nodes.
use super::*;
use crate::ssh::CommandStream;
use russh::ChannelMsg;
use tokio::time::Instant;

// Leave SSH sessions for terminals, transfers and the independent queue poll.
pub(super) const LIMIT: usize = 4;
const RENEW: Duration = Duration::from_secs(14 * 60);
const READ_TIMEOUT: Duration = Duration::from_secs(18);

pub(super) struct Session {
    channel: CommandStream,
    marker: String,
    started: Instant,
    nodes: String,
    count: usize,
}

type Sample = Result<(Vec<Value>, Vec<Value>, bool), String>;
type Samples = Vec<(usize, Sample)>;

// The only substitutions are a validated Slurm ID, bounded integers and a
// locally generated nonce. In particular, never interpolate node or job names.
fn command(probe: &JobProbe, marker: &str, interval: u64) -> Result<String, String> {
    if validate_job_id(&probe.id)?.kind == "array-group"
        || !(1..=4096).contains(&probe.node_count)
        || !marker.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err("Slurm 作业信息格式不正确".into());
    }
    // Other steps in a batch may still be starting for up to a minute.
    let idle = interval.clamp(2, 300) + 65;
    // stdin is broadcast to every rank. An EOF, missing heartbeat or TERM
    // ends this step only. The outer timeout also bounds a stalled launch.
    Ok(format!(
        r#"# Lion GPU stream v1
exec timeout -k 5s 960s srun --jobid={id} --overlap -N{n} -n{n} --ntasks-per-node=1 --label --input=all /usr/bin/env bash -c '
trap "exit 0" TERM HUP INT
SECONDS=0
while (( SECONDS < 900 )) && IFS= read -r -t {idle} request; do
    [[ "$request" == sample && $SECONDS -lt 900 ]] || break
    rc=0
    timeout -k 2s 10s /usr/bin/env nvidia-smi </dev/null 2>&1 || rc=$?
    printf "\n__LION_{marker}_END__ %s\n" "$rc"
done
exit 0
'"#,
        id = probe.id,
        n = probe.node_count
    ))
}

impl Session {
    async fn sample(&mut self, probe: &JobProbe, user: &str) -> Sample {
        self.channel.send(b"sample\n").await?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut start = 0;
        let mut ends = HashMap::new();
        loop {
            match self.channel.recv().await {
                Some(ChannelMsg::Data { data }) => {
                    if out.len() + data.len() > MAX_OUTPUT {
                        return Err("远程指令输出超过限制".into());
                    }
                    let offset = out.len();
                    out.extend_from_slice(&data);
                    for end in offset..out.len() {
                        if out[end] != b'\n' {
                            continue;
                        }
                        let line = String::from_utf8_lossy(&out[start..end]);
                        start = end + 1;
                        let Some((rank, body)) = line.trim().split_once(':') else {
                            continue;
                        };
                        let Some(code) = body.trim().strip_prefix(&self.marker) else {
                            continue;
                        };
                        let rank = rank
                            .trim()
                            .parse::<usize>()
                            .map_err(|_| "Slurm 作业信息格式不正确")?;
                        let code = code
                            .parse::<u32>()
                            .map_err(|_| "Slurm 作业信息格式不正确")?;
                        if rank >= self.count || ends.insert(rank, code).is_some() {
                            return Err("Slurm 作业信息格式不正确".into());
                        }
                    }
                    if ends.len() == self.count {
                        let text = String::from_utf8_lossy(&out);
                        let rows = text
                            .lines()
                            .filter(|line| !line.contains(&self.marker))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let mut lines = demux_labeled_lines(&rows);
                        let mut cards = Vec::new();
                        let mut processes = Vec::new();
                        let mut failed = None;
                        let mut valid = 0;
                        for rank in 0..self.count {
                            let text = lines.remove(&rank).unwrap_or_default().join("\n");
                            if is_cpu_only_output(&text) {
                                valid += 1;
                                continue;
                            }
                            let parsed = match ends[&rank] {
                                0 => rank_rows(probe, rank, user, &text),
                                124 => Err("远程指令执行超时".to_owned()),
                                code => Err(format!("查询失败（退出码 {code}）")),
                            };
                            match parsed {
                                Ok((r, p)) => {
                                    cards.extend(r);
                                    processes.extend(p);
                                    valid += 1;
                                }
                                Err(reason) => {
                                    failed.get_or_insert(reason);
                                }
                            }
                        }
                        if valid == 0 {
                            return Err(
                                failed.unwrap_or_else(|| "无法识别 nvidia-smi 状态表".into())
                            );
                        }
                        return Ok((
                            cards,
                            processes,
                            failed.is_some() || probe.invalid_node_count,
                        ));
                    }
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    err.extend_from_slice(&data[..data.len().min(8192 - err.len())]);
                }
                None
                | Some(
                    ChannelMsg::Eof
                    | ChannelMsg::Close
                    | ChannelMsg::Failure
                    | ChannelMsg::ExitSignal { .. }
                    | ChannelMsg::ExitStatus { .. },
                ) => {
                    return Err(if err.is_empty() {
                        "服务器拒绝执行远程指令".into()
                    } else {
                        limited(String::from_utf8_lossy(&err).trim())
                    });
                }
                _ => {}
            }
        }
    }
}

impl Monitor {
    pub(super) async fn use_streams(&self, batch: &[(usize, JobProbe)]) -> bool {
        let mut retries = self.stream_retry_at.lock().await;
        retries.retain(|_, at| *at > now());
        batch
            .iter()
            .any(|(_, probe)| !retries.contains_key(&probe.id))
    }

    pub(super) async fn stream_samples(
        &self,
        batch: Vec<(usize, JobProbe)>,
        user: &str,
        interval: u64,
        epoch: u64,
        deadline: Instant,
    ) -> Result<Samples, String> {
        // No pool lock across SSH I/O. Cancelling the parent drops the JoinSet
        // and all checked out channels, even if a rank has not sent a byte.
        let mut pool = std::mem::take(&mut *self.streams.lock().await);
        let mut tasks = tokio::task::JoinSet::new();
        let retries = self.stream_retry_at.lock().await.clone();
        for (order, probe) in batch {
            let old = pool.remove(&probe.id).filter(|s| {
                s.started.elapsed() < RENEW
                    && s.nodes == probe.node_list
                    && s.count == probe.node_count
            });
            let executor = self.executor.clone();
            let user = user.to_owned();
            let fallback = retries.contains_key(&probe.id);
            let cancel = self.cancel.child_token();
            tasks.spawn(async move {
                if fallback {
                    let (probe, result) = probe_one(executor, cancel, probe, user).await;
                    return (order, probe.id, None, result);
                }
                let until = if old.is_some() {
                    deadline.min(Instant::now() + READ_TIMEOUT)
                } else {
                    deadline
                };
                let request = async {
                    let mut session = match old {
                        Some(s) => s,
                        None => {
                            let nonce = uuid::Uuid::new_v4().simple().to_string();
                            let cmd = command(&probe, &nonce, interval)?;
                            let started = Instant::now();
                            let channel = executor.open_stream(&cmd).await?;
                            Session {
                                channel,
                                marker: format!("__LION_{nonce}_END__ "),
                                started,
                                nodes: probe.node_list.clone(),
                                count: probe.node_count,
                            }
                        }
                    };
                    let result = session.sample(&probe, &user).await?;
                    Ok::<_, String>((session, result))
                };
                let result = tokio::time::timeout_at(until, request)
                    .await
                    .unwrap_or_else(|_| Err("远程指令执行超时".into()));
                match result {
                    Ok((session, data)) => (order, probe.id, Some(session), Ok(data)),
                    Err(error) => (order, probe.id, None, Err(error)),
                }
            });
        }
        drop(pool);
        let mut next = HashMap::new();
        let mut samples = Vec::new();
        let mut failed = Vec::new();
        while let Some(result) = tasks.join_next().await {
            let (order, id, session, sample) = result.map_err(|_| "远程指令执行超时")?;
            if let Some(session) = session {
                next.insert(id, session);
            } else if !retries.contains_key(&id) {
                failed.push(id);
            }
            samples.push((order, sample));
        }
        let _guard = self.profile.lock().await;
        if self.cancel.is_cancelled() || epoch != self.gpu_epoch.load(Ordering::SeqCst) {
            return Err("连接已关闭".into());
        }
        // An incompatible or ended step must not downgrade other jobs.
        let mut retries = self.stream_retry_at.lock().await;
        for id in failed {
            retries.insert(id, now() + 300_000);
        }
        *self.streams.lock().await = next;
        Ok(samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn bounded_sampler_reads_only_requests_and_quits_on_eof_or_term() {
        let mut probe = job_probes(&[
            json!({"id":"123_4","nodes":1,"name":"not-an-argument","nodeList":"gpu01"}),
        ])
        .unwrap()
        .remove(0);
        let script = command(&probe, "abc123", 5).unwrap();
        assert!(script.contains("--jobid=123_4 --overlap"));
        assert!(!script.contains("not-an-argument"));
        assert!(!script.contains("scancel"));
        assert!(script.contains("timeout -k 5s 960s"));
        assert!(script.contains("read -r -t 70"));
        assert!(script.contains("SECONDS < 900"));
        probe.id = "1;exit".into();
        assert!(command(&probe, "abc123", 5).is_err());

        let bash = if cfg!(windows) {
            r"C:\Program Files\Git\bin\bash.exe"
        } else {
            "/bin/bash"
        };
        if !std::path::Path::new(bash).is_file() {
            return;
        }
        let body = script
            .split_once("bash -c '")
            .unwrap()
            .1
            .strip_suffix('\'')
            .unwrap();
        // Execute the real compute-side loop without requiring a GPU or Slurm.
        for (fake, expected) in [("echo gpu", 2), ("kill -TERM $$", 0)] {
            let body = body.replace("timeout -k 2s 10s /usr/bin/env nvidia-smi", fake);
            let output = Command::new(bash)
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    &format!("{body}\n")
                        .replace("SECONDS=0", "SECONDS=0\nexec 0<<<$'sample\\nsample'"),
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
            assert_eq!(
                String::from_utf8_lossy(&output.stdout)
                    .matches("__LION_abc123_END__ 0")
                    .count(),
                expected
            );
        }
    }
}
