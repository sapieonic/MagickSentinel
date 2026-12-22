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
    use sentinel_probe::scenario::{self, Calibration, Truth};
    use sentinel_probe::script::Script;
    use sentinel_probe::uploaded::read_channel;
    use sentinel_probe::win::{audio, endpoints, proc, sessions, widget};
    use std::path::PathBuf;
    use std::time::Duration;

    const HELP: &str = "\
call-rig endpoints                          list audio endpoints and the defaults
call-rig set-defaults --speaker N --mic N   choose the machine's defaults by name
call-rig volumes                            what loopback hears at each speaker volume
call-rig prove --out DIR                    check the virtual devices, measure delays
call-rig sessions [--for S]                 print audio sessions whenever they change
call-rig scenario NAME|all --out DIR --probe EXE [--calibration FILE]
                  [--browser EXE] [--tier A|B]
call-rig call --out DIR [--calibration FILE] STEPS
                                            place a call and note when what was played
call-rig uploaded DIR --truth DIR           judge a call from the gateway's object store
call-rig widget [--click TEXT] [--wait TEXT] [--for S]
                                            read the product's widget, or press a button
call-rig token --name EXE                   whether a process is elevated
call-rig pipe                               talk to the service as whoever runs this
call-rig start-as USER COMMAND              as another local user; CALL_RIG_PASSWORD has the
                                            password
call-rig mem --name EXE [--for S] [--every S] [--max-private-ws MB] [--max-cpu PCT]
             [--label TEXT]                 with a label, also into the job summary";

    /// Take `--name value` out of the arguments.
    fn opt(args: &mut Vec<String>, name: &str) -> Result<Option<String>> {
        let Some(i) = args.iter().position(|a| a == name) else { return Ok(None) };
        ensure!(i + 1 < args.len(), "{name} needs a value");
        args.remove(i);
        Ok(Some(args.remove(i)))
    }

    pub fn main() -> Result<()> {
        sentinel_capture::windows::ensure_com()?;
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
                        let id = endpoints::find(dir, Some(&name))?.id.0;
                        endpoints::set_default(&id)?;
                        endpoints::Volume::of(&id)?.set(1.0, false)?;
                    }
                }
                list_endpoints()
            }
            "volumes" => volumes(),
            "prove" => {
                let out = out.context("--out")?;
                let c = scenario::prove(&out)?;
                std::fs::write(out.join("calibration.json"), serde_json::to_string(&c)?)?;
                Ok(())
            }
            "sessions" => watch_sessions(seconds.unwrap_or(f64::INFINITY)),
            "scenario" => run_scenarios(args, out.context("--out")?),
            "call" => call(args, out.context("--out")?),
            "uploaded" => uploaded(args),
            "widget" => widget(args, seconds.unwrap_or(30.0)),
            "token" => {
                let name = opt(&mut args, "--name")?.context("--name")?;
                let found: Vec<_> = proc::all()?.into_iter().filter(|p| p.name == name).collect();
                ensure!(!found.is_empty(), "{name} is not running");
                for p in found {
                    println!("  {name} {}: {}", p.pid, proc::token(p.pid)?);
                }
                Ok(())
            }
            "pipe" => pipe(),
            "start-as" => {
                let [user, command] = &args[..] else { bail!("{HELP}") };
                let password = std::env::var("CALL_RIG_PASSWORD").context("CALL_RIG_PASSWORD")?;
                println!("  started process {}", proc::start_as(user, &password, command)?);
                Ok(())
            }
            "mem" => watch_memory(args, seconds.unwrap_or(30.0)),
            _ => bail!("{HELP}"),
        }
    }

    fn calibration(args: &mut Vec<String>) -> Result<Calibration> {
        Ok(match opt(args, "--calibration")? {
            Some(p) => serde_json::from_str(&std::fs::read_to_string(p)?)?,
            None => Calibration::default(),
        })
    }

    fn call(mut args: Vec<String>, out: PathBuf) -> Result<()> {
        let calibration = calibration(&mut args)?;
        let script = Script::take(&mut args)?;
        let truth = scenario::place_call(&script, calibration, &out)?;
        std::fs::write(out.join("truth.json"), serde_json::to_string(&(script.to_args(), truth))?)?;
        Ok(())
    }

    fn uploaded(mut args: Vec<String>) -> Result<()> {
        let truth = PathBuf::from(opt(&mut args, "--truth")?.context("--truth")?);
        let (mut steps, truth): (Vec<String>, Truth) =
            serde_json::from_str(&std::fs::read_to_string(truth.join("truth.json"))?)?;
        let script = Script::take(&mut steps)?;
        let dir = PathBuf::from(args.first().context("which call?")?);
        let (far, near) = (read_channel(&dir, 0)?, read_channel(&dir, 1)?);
        println!(
            "  uploaded: far {:.0} s, near {:.0} s, no segment missing",
            far.len() as f64 / 16_000.0,
            near.len() as f64 / 16_000.0
        );
        let mut failed = 0;
        scenario::judge_audio("the uploaded", &script, &truth, &far, &near, &mut |ok, what| {
            println!("  {} {what}", if ok { "ok  " } else { "FAIL" });
            failed += u32::from(!ok);
        });
        ensure!(failed == 0, "the uploaded audio is not what was said");
        Ok(())
    }

    fn widget(mut args: Vec<String>, seconds: f64) -> Result<()> {
        let press = opt(&mut args, "--click")?;
        let wait = opt(&mut args, "--wait")?;
        let start = mono_ms();
        loop {
            let shown = widget::controls();
            if let Ok(controls) = &shown {
                let shows = |t: &String| controls.iter().any(|c| c.text.contains(t.as_str()));
                let button = press
                    .as_ref()
                    .and_then(|t| controls.iter().find(|c| c.button && c.text.contains(t.as_str())));
                let ready = match (&wait, &press) {
                    (Some(text), _) => shows(text),
                    (None, Some(_)) => button.is_some(),
                    (None, None) => true,
                };
                if ready {
                    for c in controls {
                        println!("  {} {}", if c.button { "[button]" } else { "        " }, c.text);
                    }
                    println!("  after {:.1} s", (mono_ms() - start) / 1000.0);
                    if let Some(button) = button {
                        widget::click(button)?;
                    }
                    return Ok(());
                }
            }
            if mono_ms() - start > seconds * 1000.0 {
                let shown = shown.map(|c| c.into_iter().map(|c| c.text).collect::<Vec<_>>())?;
                bail!("no {:?} on the widget after {seconds} s; it shows {shown:?}", wait.or(press));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// What the service's pipe allows whoever runs this.
    fn pipe() -> Result<()> {
        use sentinel_agent::ipc::{PipeServiceClient, ServiceClient};
        use sentinel_service::ipc::codec::{Request, Response, PIPE_NAME};
        println!("  this process: {}", proc::token(std::process::id())?);
        let answer = PipeServiceClient.request(Request::GetConfig).context("GetConfig")?;
        ensure!(matches!(answer, Response::Config { .. }), "not a configuration: {answer:?}");
        println!("  the service answers with the configuration");
        let refused = proc::add_pipe_instance(PIPE_NAME).err().context(
            "this user can add an instance to the service's pipe and answer in its place",
        )?;
        println!("  adding an instance to its pipe: {refused:#}");
        Ok(())
    }

    fn list_endpoints() -> Result<()> {
        let default = |d| endpoints::default_id(d, false).unwrap_or_default();
        let (render, capture) = (default(Direction::Render), default(Direction::Capture));
        let all = sentinel_capture::windows::endpoint_loopback::enumerate_endpoints()?;
        for d in &all {
            let volume = endpoints::Volume::of(&d.id.0).and_then(|v| v.get());
            println!(
                "{} {:<8} {:<8} {}  container={}  volume={}",
                if d.id.0 == render || d.id.0 == capture { "*" } else { " " },
                format!("{:?}", d.direction),
                if d.active { "active" } else { "inactive" },
                d.friendly_name,
                d.container_id.as_deref().unwrap_or("-"),
                volume.map_or("-".into(), |(level, muted, hardware)| {
                    let (muted, hardware) =
                        (if muted { " muted" } else { "" }, if hardware { " hardware" } else { "" });
                    format!("{:.0}%{muted}{hardware}", level * 100.0)
                }),
            );
        }
        ensure!(!all.is_empty(), "no audio endpoints at all");
        Ok(())
    }

    /// Play a tone to each speaker at several volumes and print the level that endpoint
    /// loopback, the tier B far channel, reports.
    fn volumes() -> Result<()> {
        use sentinel_capture::windows::{endpoint_loopback, now_ticks};
        let all = endpoint_loopback::enumerate_endpoints()?;
        for d in all.iter().filter(|d| d.active && d.direction == Direction::Render) {
            let volume = endpoints::Volume::of(&d.id.0)?;
            let (level, muted, _) = volume.get()?;
            println!("{}: found at {:.0}%, muted {muted}", d.friendly_name, level * 100.0);
            let settings = [(level, muted), (1.0, false), (0.5, false), (0.1, false), (1.0, true)];
            for (level, muted) in settings {
                volume.set(level, muted)?;
                let mut far = endpoint_loopback::open(&d.id.0, Direction::Render)?;
                far.start(now_ticks())?;
                // The rig's own recorder beside it, to tell the device from our code.
                let mut other = audio::Recorder::open(d, true)?;
                let mut player = audio::Player::open(d)?;
                let mut tone = |n: u64| {
                    let t = n as f64 / audio::PLAY_RATE as f64;
                    ((std::f64::consts::TAU * 440.0 * t).sin() * 9_830.0) as i16
                };
                player.fill(&mut tone)?;
                player.start()?;
                let (start, mut peak, mut buf) = (mono_ms(), 0, [0i16; 1600]);
                while mono_ms() - start < 1_500.0 {
                    std::thread::sleep(Duration::from_millis(15));
                    player.fill(&mut tone)?;
                    far.pump()?;
                    other.pump()?;
                    loop {
                        let n = far.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        // The volume takes a moment to settle.
                        if mono_ms() - start > 500.0 {
                            peak = peak.max(buf[..n].iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
                        }
                    }
                }
                let raw = other.samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
                println!(
                    "  {:>3.0}% muted {muted:<5} played 9830, capture heard {peak}, the rig's recorder {raw}",
                    level * 100.0
                );
            }
            volume.set(level, muted)?;
        }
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
        let calibration = calibration(&mut args)?;
        let wanted = args.first().context("which scenario?")?;
        let mut failed = Vec::new();
        let mut ran = 0;
        for s in scenario::ALL {
            // `all` means everything this invocation can run: with a browser, the
            // browser scenarios; without, the desktop ones.
            let mine = s.app.is_browser() == browser.is_some() && !s.extra;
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
        let label = opt(&mut args, "--label")?;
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
        let (mut peak, mut peak_private) = (first.private_ws, first.private_bytes);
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
            peak_private = peak_private.max(p.private_bytes);
            last = p;
        }
        let cpu = (last.cpu_ms - first.cpu_ms) as f64 * 100.0 / (mono_ms() - start);
        println!("{name}: peak private working set {:.1} MB, {cpu:.2}% of one core", mb(peak));
        if let (Some(label), Some(path)) = (&label, std::env::var_os("GITHUB_STEP_SUMMARY")) {
            use std::io::Write;
            writeln!(
                std::fs::OpenOptions::new().create(true).append(true).open(path)?,
                "| {label} | {:.1} MB | {:.1} MB | {cpu:.2}% | {} | {} |",
                mb(peak),
                mb(peak_private),
                last.handles,
                last.threads,
            )?;
        }
        if let Some(max) = max_mb {
            ensure!(mb(peak) <= max, "private working set over the limit of {max} MB");
        }
        if let Some(max) = max_cpu {
            ensure!(cpu <= max, "CPU over the limit of {max}% of a core");
        }
        Ok(())
    }
}
