//! Read-only OpenSSH subset. Never invokes a shell.
use crate::model;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};
type Res<T> = Result<T, String>;
const BAD: &str = "SSH 配置格式不正确";
const PROXY: &str = "不支持此 ProxyCommand，仅支持 ProxyJump 和 ssh -W %h:%p 跳板命令";
const LOOP: &str = "SSH 配置存在循环或嵌套超过 8 层";
const IO: &str = "无法读取 SSH 配置文件";
pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}
pub fn expand(s: &str) -> String {
    if s == "~" || s.starts_with("~/") || s.starts_with("~\\") {
        home()
            .join(s.get(2..).unwrap_or(""))
            .to_string_lossy()
            .into_owned()
    } else {
        s.into()
    }
}
pub fn path(settings: &Value) -> PathBuf {
    settings["sshConfigPath"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(expand(s)))
        .unwrap_or_else(|| home().join(".ssh/config"))
}
pub fn settings(value: &Value) -> Value {
    let p = path(value);
    let config = Config::load(&p);
    settings_from(value, &config)
}
pub fn settings_from(value: &Value, config: &Res<Config>) -> Value {
    let p = path(value);
    json!({"path":value["sshConfigPath"],"defaultPath":path(&Value::Null),"resolvedPath":p,"exists":p.is_file(),"hostCount":config.as_ref().map_or(0,|c|c.aliases.len()),"error":config.as_ref().err()})
}
fn words(line: &str) -> Res<Vec<String>> {
    let mut out = vec![];
    let mut word = String::new();
    let mut quote = None;
    let mut it = line.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\'
            && quote != Some('\'')
            && it.peek().is_some_and(|v| {
                matches!(v, '"' | '\'') || (quote.is_none() && matches!(v, ' ' | '#'))
            })
        {
            word.push(it.next().unwrap());
        } else if quote == Some(c) {
            quote = None
        } else if quote.is_some() {
            word.push(c)
        } else if matches!(c, '\'' | '"') {
            quote = Some(c)
        } else if c == '#' {
            break;
        } else if c.is_whitespace() {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word))
            }
        } else {
            word.push(c)
        }
    }
    if quote.is_some() {
        return Err(BAD.into());
    }
    if !word.is_empty() {
        out.push(word)
    }
    Ok(out)
}
type Rule = (String, Vec<String>);
fn rule(line: &str) -> Res<Rule> {
    let line = line.trim();
    let i = line
        .find(|c: char| c == '=' || c.is_whitespace())
        .ok_or(BAD)?;
    let rest = line[i..].trim_start();
    let args = words(rest.strip_prefix('=').unwrap_or(rest))?;
    if args.is_empty() {
        return Err(BAD.into());
    }
    Ok((line[..i].to_ascii_lowercase(), args))
}
fn matches_host(patterns: &[String], name: &str) -> bool {
    let mut positive = false;
    for p in patterns {
        let neg = p.starts_with('!');
        let pat = p.trim_start_matches('!').to_ascii_lowercase();
        if !pat.contains(['*', '?']) {
            if pat.eq_ignore_ascii_case(name) {
                if neg {
                    return false;
                }
                positive = true
            }
            continue;
        }
        let re = regex::escape(&pat).replace("\\*", ".*").replace("\\?", ".");
        if regex::Regex::new(&format!("^{re}$"))
            .is_ok_and(|r| r.is_match(&name.to_ascii_lowercase()))
        {
            if neg {
                return false;
            }
            positive = true;
        }
    }
    positive
}
#[derive(Default)]
pub struct Config {
    aliases: Vec<String>,
    rules: Vec<Rule>,
}
impl Config {
    pub fn load(p: &Path) -> Res<Self> {
        if p.try_exists().map_err(|_| IO)? {
            Self::load_required(p)
        } else {
            Ok(Self::default())
        }
    }
    // A missing default file is allowed. An explicitly selected file must
    // actually be read, otherwise a typo would unlink all synchronized hosts.
    pub fn load_required(p: &Path) -> Res<Self> {
        let mut c = Self::default();
        c.read(p, &mut vec![], &[])?;
        Ok(c)
    }
    fn read(&mut self, p: &Path, stack: &mut Vec<PathBuf>, parents: &[Vec<String>]) -> Res<()> {
        let real = p.canonicalize().map_err(|_| IO)?;
        if stack.contains(&real) || stack.len() > 8 {
            return Err(LOOP.into());
        }
        stack.push(real);
        let mut context = vec![];
        if !p.is_file() || p.metadata().map_err(|_| IO)?.len() > 4_194_304 {
            return Err(IO.into());
        }
        for line in fs::read_to_string(p)
            .map_err(|_| IO)?
            .trim_start_matches('\u{feff}')
            .lines()
        {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, args) = rule(line)?;
            if key == "port" {
                port(&args[0])?;
            }
            if key == "include" {
                for arg in args {
                    let pattern = expand(&arg);
                    for base in [
                        p.parent().unwrap_or(Path::new("")).to_owned(),
                        home().join(".ssh"),
                    ] {
                        let mut found = false;
                        for item in
                            glob::glob(&base.join(&pattern).to_string_lossy()).map_err(|_| BAD)?
                        {
                            let file = item.map_err(|_| IO)?;
                            if file.is_file() {
                                found = true;
                                self.rules.push(("begin-include".into(), vec![]));
                                let mut nested = parents.to_vec();
                                if !context.is_empty() {
                                    nested.push(context.clone())
                                }
                                self.read(&file, stack, &nested)?;
                                self.rules.push(("end-include".into(), vec![]));
                            }
                        }
                        if found || Path::new(&pattern).is_absolute() {
                            break;
                        }
                    }
                }
                continue;
            }
            if key == "match" {
                context = if args.len() == 1 && args[0].eq_ignore_ascii_case("all") {
                    vec![]
                } else {
                    vec!["!*".to_string()]
                };
            }
            if key == "host" {
                context = args.clone();
                for a in &args {
                    if !a.starts_with('!')
                        && !a.contains(['*', '?'])
                        && parents.iter().all(|p| matches_host(p, a))
                        && self.alias(a).is_none()
                    {
                        self.aliases.push(a.clone())
                    }
                }
            }
            if self.rules.len() > 50000 {
                return Err(BAD.into());
            }
            self.rules.push((key, args))
        }
        stack.pop();
        Ok(())
    }
    pub fn alias(&self, name: &str) -> Option<&str> {
        self.aliases
            .iter()
            .find(|a| a.eq_ignore_ascii_case(name))
            .map(String::as_str)
    }
    pub fn list(&self) -> Value {
        Value::Array(self.aliases.iter().map(|alias| match self.draft(alias) {
            Ok(mut draft) => {
                draft["sshConfigAlias"] = json!(alias);
                draft["syncWithSshConfig"] = json!(true);
                json!({
                    "alias":alias, "host":draft["host"], "port":draft["port"],
                    "username":draft["username"], "authType":draft["authType"],
                    "keyPath":draft["keyPath"], "jumpCount":model::jump_hosts(&draft).len(),
                    "strictHostKeyChecking":draft["strictHostKeyChecking"],
                    "userKnownHostsFile":draft["userKnownHostsFile"], "draft":draft, "error":null
                })
            }
            Err(error) => json!({"alias":alias,"error":error,"draft":null}),
        }).collect())
    }
    pub fn draft(&self, name: &str) -> Res<Value> {
        self.resolve(name, vec![], &mut vec![])
    }
    fn resolve(&self, name: &str, mut rules: Vec<Rule>, stack: &mut Vec<String>) -> Res<Value> {
        if stack.len() > 8 || stack.iter().any(|v| v.eq_ignore_ascii_case(name)) {
            return Err(LOOP.into());
        }
        stack.push(name.into());
        // CLI options precede file options. Lookups below use the first value
        // except for identities and certificates, which accumulate in order.
        let mut active = true;
        let mut includes = vec![];
        let mut unsupported = false;
        for (key, args) in &self.rules {
            match key.as_str() {
                "begin-include" => includes.push((active, unsupported)),
                "end-include" => {
                    if let Some((prev, unknown)) = includes.pop() {
                        active = prev;
                        unsupported = unknown
                    }
                }
                _ if includes.contains(&(false, false)) => continue,
                "host" => {
                    active = matches_host(args, name);
                    unsupported = false
                }
                "match" => {
                    active = args.len() == 1 && args[0].eq_ignore_ascii_case("all");
                    unsupported = !active
                }
                "proxyjump"
                | "proxycommand"
                | "hostname"
                | "port"
                | "user"
                | "identitiesonly"
                | "identityagent"
                | "identityfile"
                | "certificatefile"
                | "stricthostkeychecking"
                | "userknownhostsfile"
                    if unsupported || includes.iter().any(|(_, unknown)| *unknown) =>
                {
                    return Err("不支持包含连接路由或安全指令的 SSH Match 条件".into())
                }
                _ if active => rules.push((key.clone(), args.clone())),
                _ => (),
            }
        }
        let get = |k: &str| rules.iter().find(|r| r.0 == k).map(|r| r.1[0].as_str());
        let user = get("user")
            .map(str::to_owned)
            .or_else(|| std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).ok())
            .unwrap_or_default();
        let port = port(get("port").unwrap_or("22"))?;
        let host = tokens(get("hostname").unwrap_or(name), name, name, &user, port);
        let file = |v: &str| expand(&tokens(v, name, &host, &user, port));
        let paths = |k: &str| {
            rules
                .iter()
                .filter(|r| r.0 == k && !r.1[0].eq_ignore_ascii_case("none"))
                .map(|r| file(&r.1[0]))
                .collect::<Vec<_>>()
        };
        let mut ids = vec![];
        for (k, v) in &rules {
            if k == "identityfile" {
                if v[0].eq_ignore_ascii_case("none") {
                    if ids.is_empty() {
                        ids.push("none".into());
                    }
                    break;
                }
                let p = file(&v[0]);
                if !ids.contains(&p) {
                    ids.push(p);
                }
            }
        }
        let strict = match get("stricthostkeychecking")
            .unwrap_or("ask")
            .to_ascii_lowercase()
            .as_str()
        {
            "no" | "off" => "no",
            "yes" | "on" => "yes",
            "accept-new" => "accept-new",
            "ask" => "ask",
            _ => return Err(BAD.into()),
        };
        let mut hops = vec![];
        if let Some((key, values)) = rules
            .iter()
            .find(|r| matches!(r.0.as_str(), "proxyjump" | "proxycommand"))
        {
            if !values[0].eq_ignore_ascii_case("none") || values.len() != 1 {
                let commands = if key == "proxyjump" {
                    if values.len() != 1 {
                        return Err(BAD.into());
                    }
                    values[0]
                        .split(',')
                        .map(|a| parse(vec![a.into()], false))
                        .collect::<Res<Vec<_>>>()?
                } else {
                    let args = if values.len() == 1 {
                        words(&values[0])?
                    } else {
                        values.clone()
                    };
                    vec![parse(args, true).map_err(|_| PROXY)?]
                };
                for cmd in commands {
                    let mut hop = if let Some(f) = cmd.file {
                        load_override(&f)?.resolve(&cmd.target, cmd.rules, stack)?
                    } else {
                        self.resolve(&cmd.target, cmd.rules, stack)?
                    };
                    hops.extend_from_slice(model::jump_hosts(&hop));
                    hop.as_object_mut().unwrap().remove("jumpHosts");
                    hops.push(hop);
                    if hops.len() > 8 {
                        return Err(LOOP.into());
                    }
                }
            }
        }
        stack.pop();
        let certificates = paths("certificatefile");
        let mut draft = json!({
            "name": name.chars().scan(0,|len,c|{*len+=c.len_utf16();(*len<=80).then_some(c)}).collect::<String>(),
            "host":host,"port":port,"username":user,"authType":"auto",
            "keyPath":ids.first().filter(|s|*s!="none").cloned().unwrap_or_default(),"identityFiles":ids,
            "certificateFile":certificates.first(),"identityAgent":get("identityagent").map(file),
            "strictHostKeyChecking":strict,"userKnownHostsFile":get("userknownhostsfile").map(file),
            "jumpHosts":hops
        });
        if certificates.len() > 1 {
            draft["certificateFiles"] = json!(certificates)
        }
        if let Some(s) = get("identitiesonly") {
            draft["identitiesOnly"] = json!(match s.to_ascii_lowercase().as_str() {
                "yes" | "on" => true,
                "no" | "off" => false,
                _ => return Err(BAD.into()),
            })
        }
        model::normalize_profile(&draft)
    }
}
fn tokens(v: &str, n: &str, h: &str, r: &str, p: u16) -> String {
    let mut it = v.chars();
    let mut out = String::new();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push_str(n),
            Some('h') => out.push_str(h),
            Some('r') => out.push_str(r),
            Some('p') => out.push_str(&p.to_string()),
            Some('%') | None => out.push('%'),
            Some(c) => {
                out.push('%');
                out.push(c)
            }
        }
    }
    out
}
fn port(v: &str) -> Res<u16> {
    v.parse::<u16>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| "SSH 端口应在 1–65535 之间".into())
}
#[derive(Default)]
struct Command {
    target: String,
    file: Option<String>,
    rules: Vec<Rule>,
}
fn parse(mut args: Vec<String>, proxy: bool) -> Res<Command> {
    if args.first().is_some_and(|v| {
        matches!(
            v.rsplit(['\\', '/'])
                .next()
                .unwrap()
                .to_ascii_lowercase()
                .as_str(),
            "ssh" | "ssh.exe"
        )
    }) && (proxy || args.len() > 1)
    {
        args.remove(0);
    } else if proxy {
        return Err(PROXY.into());
    }
    let mut cmd = Command::default();
    let mut forward = false;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with('-') {
            if it.next().is_some() {
                return Err(BAD.into());
            }
            let target = arg.strip_prefix("ssh://").unwrap_or(&arg);
            let host = if let Some((u, h)) = target.rsplit_once('@') {
                cmd.rules.push(("user".into(), vec![u.into()]));
                h
            } else {
                target
            };
            let host = if let Some((h, p)) = host
                .rsplit_once(':')
                .filter(|(h, _)| !h.contains(':') || h.ends_with(']'))
            {
                cmd.rules.push(("port".into(), vec![p.into()]));
                h
            } else {
                host
            };
            cmd.target = host.trim_matches(['[', ']']).into();
            break;
        }
        if arg.len() > 1 && arg[1..].chars().all(|c| "AaCfNnqTtvXxY46".contains(c)) {
            continue;
        }
        let flag = arg.get(1..2).ok_or(BAD)?;
        let v = if arg.len() > 2 {
            arg[2..].to_owned()
        } else {
            it.next().ok_or(BAD)?
        };
        match flag {
            "W" if proxy && matches!(v.as_str(), "%h:%p" | "[%h]:%p") => forward = true,
            "F" => cmd.file = Some(expand(&v)),
            "o" => {
                let (k, mut values) = rule(&v)?;
                if matches!(
                    k.as_str(),
                    "identityfile" | "certificatefile" | "identityagent" | "userknownhostsfile"
                ) {
                    values = vec![values.join(" ")]
                }
                cmd.rules.push((k, values))
            }
            "p" | "l" | "i" | "J" => cmd.rules.push((
                match flag {
                    "p" => "port",
                    "l" => "user",
                    "i" => "identityfile",
                    _ => "proxyjump",
                }
                .into(),
                vec![v],
            )),
            _ => return Err(BAD.into()),
        }
    }
    if proxy && !forward
        || cmd.target.is_empty()
        || cmd
            .target
            .contains([';', '|', '&', '\x60', '$', '>', '<', '/', ' '])
    {
        return Err(BAD.into());
    }
    Ok(cmd)
}
fn load_override(f: &str) -> Res<Config> {
    if f.eq_ignore_ascii_case("none") {
        return Ok(Config::default());
    }
    if !Path::new(f).is_file() {
        return Err(IO.into());
    }
    Config::load(Path::new(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contexts_and_disabled_identity() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("config");
        fs::write(d.path().join("nested"), "Host hidden\n User wrong").unwrap();
        fs::write(
            d.path().join("middle"),
            "Include nested\nPort 2222\nHost other",
        )
        .unwrap();
        fs::write(
            &f,
            "Host x\n Include middle\n User bob\n IdentitiesOnly yes\n IdentityFile none",
        )
        .unwrap();
        let c = Config::load(&f).unwrap();
        assert_eq!(c.aliases, ["x"]);
        let p = c.draft("x").unwrap();
        assert_eq!(p["port"], 2222);
        assert_eq!(p["username"], "bob");
        assert_eq!(p["identityFiles"], json!(["none"]));
        assert_eq!(p["keyPath"], "");
        for condition in ["all", "host x", "exec false"] {
            fs::write(
                &f,
                format!("Host x\nMatch {condition}\nProxyCommand nc %h %p"),
            )
            .unwrap();
            let err = Config::load(&f).unwrap().draft("x").unwrap_err();
            assert!(err.contains(if condition == "all" {
                "ProxyCommand"
            } else {
                "Match"
            }));
        }
    }
    #[test]
    fn leonardo() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config");
        fs::write(&p,"\u{feff}Include *.conf\r\nHost leo?* !leox\n User alice\nHost leonardo other\nHostName=%h.example # comment\nPort 2222\nProxyJump u@gate:24\nIdentityFile \"key %n-%r-%p-%%\"\nStrictHostKeyChecking off\nUserKnownHostsFile NUL\nHost *\nUser bob\nPort 22").unwrap();
        fs::write(
            dir.path().join("gate.conf"),
            "Host gate\nHostName gateway\nProxyCommand none",
        )
        .unwrap();
        let cfg = Config::load(&p).unwrap();
        let listed = cfg.list();
        let entry = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["alias"] == "leonardo")
            .unwrap();
        assert_eq!(entry["draft"]["syncWithSshConfig"], true);
        assert_eq!(entry["draft"]["sshConfigAlias"], "leonardo");
        assert_eq!(entry["draft"]["keyPath"], "key leonardo-alice-2222-%");
        assert_eq!(entry["draft"]["strictHostKeyChecking"], "no");
        assert_eq!(entry["draft"]["userKnownHostsFile"], "NUL");
        assert_eq!(entry["draft"]["jumpHosts"][0]["host"], "gateway");
        assert_eq!(entry["draft"]["jumpHosts"][0]["port"], 24);
        assert_eq!(entry["draft"]["jumpHosts"][0]["username"], "u");
        assert_eq!(cfg.draft("leox").unwrap()["username"], "bob");
    }
    #[test]
    fn overrides_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("other file");
        fs::write(&p,"Host alias\nUser u\nPort=2200\nIdentityFile ~/id1\nIdentityFile ~/id2\nIdentitiesOnly yes\nCertificateFile %h:%p-%n-%r\nIdentityAgent none\nStrictHostKeyChecking accept-new").unwrap();
        let draft = Config::load(&p).unwrap().draft("alias").unwrap();
        assert_eq!(draft["certificateFile"], "alias:2200-alias-u");
        assert_eq!(draft["identitiesOnly"], true);
        assert_eq!(draft["identityFiles"][1], expand("~/id2"));
        assert_eq!(draft["strictHostKeyChecking"], "accept-new");
        fs::write(&p, "Host bad\nPort 0\n").unwrap();
        assert!(Config::load(&p).is_err());
    }
    #[test]
    fn proxies() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config");
        for w in ["-W %h:%p", "-W [%h]:%p", "-W%h:%p"] {
            fs::write(&p,format!("Host target\nProxyCommand /bin/ssh -q -p 23 {w} gate\nHost gate\nProxyJump first")).unwrap();
            let draft = Config::load(&p).unwrap().draft("target").unwrap();
            assert_eq!(draft["jumpHosts"][1]["port"], 23);
        }
        for proxy in ["nc %h %p", "ssh -W %h:%p foo | sh", "cloudflared", "socat"] {
            fs::write(&p, format!("Host target\nProxyCommand {proxy}")).unwrap();
            assert_eq!(Config::load(&p).unwrap().draft("target").unwrap_err(), PROXY);
        }
        fs::write(&p, "Host a\nProxyJump b\nHost b\nProxyJump a").unwrap();
        assert_eq!(Config::load(&p).unwrap().draft("a").unwrap_err(), LOOP);
        fs::write(&p, "Include config").unwrap();
        assert!(Config::load(&p).is_err());
    }

    #[test]
    fn unsupported_match_rejects_all_security_and_routing_directives_without_exec() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        let marker = dir.path().join("exec-ran");
        let directives = [
            "ProxyJump gate",
            "ProxyCommand ssh -W %h:%p gate",
            "IdentitiesOnly yes",
            "IdentityAgent none",
            "IdentityFile ~/.ssh/custom_key",
            "CertificateFile ~/.ssh/custom-cert.pub",
            "StrictHostKeyChecking yes",
            "UserKnownHostsFile /dev/null",
        ];
        for directive in directives {
            for condition in [
                format!("exec \"touch {}\"", marker.display()),
                "host x".into(),
                "user alice".into(),
            ] {
                fs::write(&cfg, format!("Host x\nMatch {condition}\n {directive}\n")).unwrap();
                let err = Config::load(&cfg).unwrap().draft("x").unwrap_err();
                assert!(err.contains("Match"), "{condition} + {directive} -> {err}");
                assert!(!marker.exists());
            }
        }
        // Included file under unsupported Match must also reject security directives.
        let child = dir.path().join("child.conf");
        fs::write(&child, "Host *\n StrictHostKeyChecking yes\n").unwrap();
        fs::write(&cfg, "Host x\nMatch host x\n Include child.conf\n").unwrap();
        assert!(Config::load(&cfg).unwrap().draft("x").unwrap_err().contains("Match"));
        // Match all remains supported.
        fs::write(&cfg, "Host x\nMatch all\n IdentitiesOnly yes\n StrictHostKeyChecking yes\n").unwrap();
        let draft = Config::load(&cfg).unwrap().draft("x").unwrap();
        assert_eq!(draft["identitiesOnly"], true);
        assert_eq!(draft["strictHostKeyChecking"], "yes");
        // IdentityFile none before a later Host * IdentityFile disables defaults and later files.
        fs::write(&cfg, "Host x\n IdentityFile none\n CertificateFile ~/cert.pub\nHost *\n IdentityFile ~/fallback\n").unwrap();
        let draft = Config::load(&cfg).unwrap().draft("x").unwrap();
        assert_eq!(draft["identityFiles"], json!(["none"]));
        assert_eq!(draft["keyPath"], "");
        assert_eq!(draft["certificateFile"], expand("~/cert.pub"));
    }
}
