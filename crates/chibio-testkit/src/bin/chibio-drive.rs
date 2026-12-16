//! `chibio-drive`: drives an experiment on a running stack by hand, for device
//! tests while `chibioctl` is being reworked (WP13c). Talks to the manager's
//! control socket, the HAL's and the reactors' external sockets.
//!
//! ```text
//! chibio-drive --socket-dir S devices
//! chibio-drive --socket-dir S create NAME name=path... [--activate a,b]   # every HAL device a member
//! chibio-drive --socket-dir S set SLOT|all VAR VALUE                      # VAR without `var/`
//! chibio-drive --socket-dir S activate|deactivate SLOT|all SCRIPT
//! chibio-drive --socket-dir S all-off SLOT|all
//! chibio-drive --socket-dir S status [VAR...]                             # one line per reactor
//! chibio-drive --socket-dir S end
//! ```

use std::path::PathBuf;
use std::time::Duration;

use chibio_api::control::{CreateExperiment, MemberSpec, ReactorControl, ScriptSpec};
use chibio_api::hal::Controller;
use chibio_api::ids::DeviceId;
use chibio_api::stream::PlainValue;
use chibio_cq::services::hal::HalClient;
use chibio_cq::services::reactor::{self as reactor_wire, ReactorClient};

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("chibio-drive: {msg}");
    std::process::exit(1);
}

fn parse_value(s: &str) -> PlainValue {
    match s {
        "true" => PlainValue::Bool(true),
        "false" => PlainValue::Bool(false),
        _ => {
            if let Ok(i) = s.parse::<i64>() {
                PlainValue::Int(i)
            } else if let Ok(f) = s.parse::<f64>() {
                PlainValue::Float(f)
            } else {
                PlainValue::String(s.to_string())
            }
        }
    }
}

struct Ctx {
    sock: PathBuf,
    hal: HalClient,
}

impl Ctx {
    /// (slot, device) of every device the HAL lists, by slot.
    fn devices(&self) -> Vec<(String, DeviceId)> {
        let mut l = self.hal.devices().unwrap_or_else(|e| die(format!("devices: {e}")));
        l.sort_by_key(|d| d.slot);
        l.into_iter().map(|d| (format!("{:?}", d.slot), d.device_id)).collect()
    }
    fn reactor(&self, d: &DeviceId) -> ReactorClient {
        ReactorClient::new(reactor_wire::ext_socket_path(&self.sock, d), "chibio-drive").with_deadline(Duration::from_secs(20))
    }
    fn select(&self, which: &str) -> Vec<(String, DeviceId)> {
        let all = self.devices();
        if which == "all" {
            return all;
        }
        let v: Vec<_> = all.into_iter().filter(|(s, d)| s == which || d.as_str() == which).collect();
        if v.is_empty() {
            die(format!("no device {which}"));
        }
        v
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut sock = PathBuf::from("/tmp/chibio");
    if args.first().map(String::as_str) == Some("--socket-dir") && args.len() >= 2 {
        sock = PathBuf::from(&args[1]);
        args.drain(..2);
    }
    let hal = HalClient::new(chibio_cq::services::hal::ext_socket_path(&sock), "chibio-drive").with_deadline(Duration::from_secs(20));
    let cx = Ctx { sock: sock.clone(), hal };
    let manager = || {
        chibio_manager::api::ControlClient::new(chibio_manager::control_socket(&sock)).with_deadline(Duration::from_secs(120))
    };
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["devices"] => {
            for (s, d) in cx.devices() {
                println!("{s} {d}");
            }
        }
        ["create", name, rest @ ..] => {
            let mut scripts = Vec::new();
            let mut activate = Vec::new();
            let mut it = rest.iter();
            while let Some(x) = it.next() {
                if *x == "--activate" {
                    activate = it.next().unwrap_or_else(|| die("--activate needs a list")).split(',').map(String::from).collect();
                } else if let Some((n, p)) = x.split_once('=') {
                    scripts.push(ScriptSpec { name: n.into(), path: p.into() });
                } else {
                    die(format!("bad script spec {x}"));
                }
            }
            let members = cx
                .devices()
                .into_iter()
                .map(|(_, d)| MemberSpec { device: d, scripts: scripts.clone(), activate: activate.clone() })
                .collect();
            let req = CreateExperiment { name: (*name).into(), confirm_time: None, default_config: None, members };
            match manager().create_experiment(req) {
                Ok(e) => println!("{e:?}"),
                Err(e) => die(format!("create_experiment: {e}")),
            }
        }
        ["end"] => match manager().end_experiment() {
            Ok(e) => println!("{e:?}"),
            Err(e) => die(format!("end_experiment: {e}")),
        },
        ["set", which, var, value] => {
            for (s, d) in cx.select(which) {
                match cx.reactor(&d).set_value(&format!("var/{var}"), parse_value(value)) {
                    Ok(v) => println!("{s} {var} = {v:?}"),
                    Err(e) => println!("{s} {var}: {e}"),
                }
            }
        }
        [op @ ("activate" | "deactivate"), which, script] => {
            for (s, d) in cx.select(which) {
                let r = cx.reactor(&d);
                let res = if *op == "activate" { r.activate_script(script) } else { r.deactivate_script(script) };
                println!("{s} {op} {script}: {res:?}");
            }
        }
        ["all-off", which] => {
            for (s, d) in cx.select(which) {
                println!("{s} all-off: {:?}", cx.reactor(&d).deactivate_all());
            }
        }
        ["status", vars @ ..] => {
            for (s, d) in cx.devices() {
                let r = cx.reactor(&d);
                let phase = r.lifecycle_state().map(|l| format!("{:?}", l.phase)).unwrap_or_else(|e| format!("lifecycle: {e}"));
                let st = match r.status() {
                    Ok(st) => st
                        .scripts
                        .iter()
                        .map(|x| {
                            format!(
                                "{}:{:?}{}{}{}",
                                x.name,
                                x.state,
                                x.last_run
                                    .as_ref()
                                    .map(|r| format!(" last={}@{}+{:.4}s{}", r.handler, r.started.0, r.duration_s, if r.ok { "" } else { "!" }))
                                    .unwrap_or_default(),
                                if x.rt_demotions > 0 { format!(" demotions={}", x.rt_demotions) } else { String::new() },
                                x.last_error.as_ref().map(|e| format!(" err={e:?}")).unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                    Err(e) => format!("status: {e}"),
                };
                let mut line = format!("{s} {phase} [{st}]");
                if !vars.is_empty() {
                    match r.variables() {
                        Ok(snap) => {
                            for v in vars.iter() {
                                let x = snap.vars.iter().find(|e| e.meta.name.as_str() == *v).map(|e| format!("{:?}", e.value));
                                line.push_str(&format!(" {v}={}", x.unwrap_or_else(|| "-".into())));
                            }
                        }
                        Err(e) => line.push_str(&format!(" variables: {e}")),
                    }
                }
                println!("{line}");
            }
        }
        _ => die("usage: see the module docs (devices | create | set | activate | deactivate | all-off | status | end)"),
    }
}
