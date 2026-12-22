//! Drives call-detection tests on a Windows machine with virtual audio devices.
//! `client/e2e/README.md` has the setup.

fn main() -> anyhow::Result<()> {
    imp::main()
}

#[cfg(not(windows))]
mod imp {
    pub fn main() -> anyhow::Result<()> {
        anyhow::bail!("call-rig needs Windows")
    }
}

#[cfg(windows)]
mod imp {
    use anyhow::{bail, ensure, Context, Result};
    use sentinel_capture::device::Direction;
    use sentinel_probe::clock::mono_ms;
    use sentinel_probe::scenario::{self, App, Calibration};
    use sentinel_probe::script::Script;
    use sentinel_probe::voice::{Speaker, Voice};
    use sentinel_probe::win::{audio, endpoints, proc, sessions};
    use std::path::PathBuf;
    use std::time::Duration;

    const HELP: &str = "\
call-rig endpoints                          list audio endpoints and the defaults
call-rig set-defaults --speaker N --mic N   choose the machine's defaults by name
call-rig prove --out DIR                    check the virtual devices, measure delays
call-rig sessions [--for S]                 print audio sessions whenever they change
call-rig scenario NAME|all --out DIR --probe EXE [--calibration FILE]
                  [--browser EXE] [--tier A|B]
call-rig call STEPS                         run fake-call and speak the agent's part
call-rig mem --name EXE [--for S] [--every S] [--max-private-ws MB] [--max-cpu PCT]";

    /// Take `--name value` out of the arguments.
    fn opt(args: &mut Vec<String>, name: &str) -> Result<Option<String>> {
        let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
        ensure!(i + 1 < args.len(), "{name} needs a value");
        args.remove(i);
        Ok(Some(args.remove(i)))
    }

    pub fn main() -> Result<()> {
        let _com = sentinel_capture::windows::ComGuard::new()?;
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        if args.is_empty() {
            bail!("{HELP}");
        }
        let command = args.remove(0);
        let out = opt(&mut args, "--out")?.map(PathBuf::from);
        let seconds = opt(&mut args, "--for")?.map(|s| s.parse::<f64>()).transpose()?;
        match command.as_str() {
            "endpoints" => list_endpoints(),
            "set-defaults" => {
                for (flag, dir) in
                    [("--speaker", Direction::Render), ("--mic", Direction::Capture)]
                {
                    if let Some(name) = opt(&mut args, flag)? {
                        endpoints::set_default(&endpoints::find(dir, Some(&name))?.id.0)?;
                    }
                }
                list_endpoints()
            }
            "prove" => {
                let out = out.context("--out")?;
                let c = scenario::prove(&out)?;
                std::fs::write(out.join("calibration.json"), serde_json::to_string(&c)?)?;
                Ok(())
            }
            "sessions" => watch_sessions(seconds.unwrap_or(f64::INFINITY)),
            "scenario" => run_scenarios(args, out.context("--out")?),
            "call" => call(args),
            "mem" => watch_memory(args, seconds.unwrap_or(30.0)),
            _ => bail!("{HELP}"),
        }
    }

    fn call(mut args: Vec<String>) -> Result<()> {
        let script = Script::take(&mut args)?;
        let start_at = mono_ms() + 1_000.0;
        let mut app =
            std::process::Command::new(std::env::current_exe()?.with_file_name("fake-call.exe"))
                .args(script.to_args())
                .args(["--start-at", &start_at.to_string()])
                .spawn()?;
        let cable = endpoints::find(Direction::Render, Some(scenario::CABLE_IN))?;
        let (voice, near) = (Voice::new(Speaker::Near), script.near());
        audio::play_spans(&cable, &voice, &near, 0, script.duration_ms(), start_at)?;
        ensure!(app.wait()?.success(), "fake-call failed");
        Ok(())
    }

    fn list_endpoints() -> Result<()> {
        let default = |d| endpoints::default_id(d, false).unwrap_or_default();
        let (render, capture) = (default(Direction::Render), default(Direction::Capture));
        let all = sentinel_capture::windows::endpoint_loopback::enumerate_endpoints()?;
        for d in &all {
            println!(
                "{} {:<8} {:<8} {}  container={}",
                if d.id.0 == render || d.id.0 == capture { "*" } else { " " },
                format!("{:?}", d.direction),
                if d.active { "active" } else { "inactive" },
                d.friendly_name,
                d.container_id.as_deref().unwrap_or("-"),
            );
        }
        ensure!(!all.is_empty(), "no audio endpoints at all");
        Ok(())
    }

    fn watch_sessions(seconds: f64) -> Result<()> {
        let start = mono_ms();
        let mut last = Vec::new();
        while mono_ms() - start < seconds * 1000.0 {
            let t = mono_ms();
            let now = sessions::list()?;
            if now != last {
                println!(
                    "{}",
                    serde_json::json!({ "mono_ms": t, "took_ms": mono_ms() - t, "sessions": now })
                );
                last = now;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn run_scenarios(mut args: Vec<String>, out: PathBuf) -> Result<()> {
        let probe = opt(&mut args, "--probe")?.context("--probe")?;
        let browser = opt(&mut args, "--browser")?.map(PathBuf::from);
        let tier = opt(&mut args, "--tier")?;
        let calibration: Calibration = match opt(&mut args, "--calibration")? {
            Some(p) => serde_json::from_str(&std::fs::read_to_string(p)?)?,
            None => Calibration::default(),
        };
        let wanted = args.first().context("which scenario?")?;
        let mut failed = Vec::new();
        let mut ran = 0;
        for s in scenario::ALL {
            // `all` means everything this invocation can run: with a browser, the
            // browser scenarios; without, the desktop ones.
            let mine = (s.app == App::Browser) == browser.is_some();
            if wanted != s.name && !(wanted == "all" && mine) {
                continue;
            }
            ran += 1;
            println!("== {}: {}", s.name, s.script);
            let checks = scenario::run(
                s,
                probe.as_ref(),
                browser.as_deref(),
                tier.as_deref(),
                calibration,
                &out,
            );
            match checks {
                Ok(checks) => {
                    for c in &checks {
                        println!("  {} {}", if c.ok { "ok  " } else { "FAIL" }, c.what);
                    }
                    if checks.iter().any(|c| !c.ok) {
                        failed.push(s.name);
                    }
                }
                Err(e) => {
                    println!("  FAIL {e:#}");
                    failed.push(s.name);
                }
            }
        }
        ensure!(ran > 0, "no scenario called {wanted}");
        ensure!(failed.is_empty(), "failed: {}", failed.join(", "));
        println!("{ran} scenarios passed");
        Ok(())
    }

    fn watch_memory(mut args: Vec<String>, seconds: f64) -> Result<()> {
        let name = opt(&mut args, "--name")?.context("--name")?;
        let number = |v: Option<String>| v.map(|s| s.parse::<f64>()).transpose();
        let every = number(opt(&mut args, "--every")?)?.unwrap_or(5.0);
        let max_mb = number(opt(&mut args, "--max-private-ws")?)?;
        let max_cpu = number(opt(&mut args, "--max-cpu")?)?;
        let find = || -> Result<proc::Proc> {
            proc::all()?
                .into_iter()
                .find(|p| p.name.eq_ignore_ascii_case(&name))
                .with_context(|| format!("{name} is not running"))
        };
        let mb = |b: u64| b as f64 / 1_048_576.0;
        let (start, first) = (mono_ms(), find()?);
        let mut peak = first.private_ws;
        let mut last = first.clone();
        while mono_ms() - start < seconds * 1000.0 {
            std::thread::sleep(Duration::from_secs_f64(every));
            let p = find()?;
            ensure!(p.pid == first.pid, "{name} restarted: pid {} became {}", first.pid, p.pid);
            println!(
                "{:>6.0}s private_ws {:>6.1} MB  ws {:>6.1} MB  private {:>6.1} MB  handles {:>4}  threads {:>3}  cpu {:>5} ms",
                (mono_ms() - start) / 1000.0,
                mb(p.private_ws),
                mb(p.ws),
                mb(p.private_bytes),
                p.handles,
                p.threads,
                p.cpu_ms - last.cpu_ms,
            );
            peak = peak.max(p.private_ws);
            last = p;
        }
        let cpu = (last.cpu_ms - first.cpu_ms) as f64 * 100.0 / (mono_ms() - start);
        println!("{name}: peak private working set {:.1} MB, {cpu:.2}% of one core", mb(peak));
        if let Some(max) = max_mb {
            ensure!(mb(peak) <= max, "private working set over the limit of {max} MB");
        }
        if let Some(max) = max_cpu {
            ensure!(cpu <= max, "CPU over the limit of {max}% of a core");
        }
        Ok(())
    }
}
