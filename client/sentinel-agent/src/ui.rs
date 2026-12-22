//! The widget's side of the agent, on the process's main thread.
//!
//! Apart from the [`Agent`](crate::agent::Agent) because that one waits for the network,
//! and a person signing out, or Windows ending the session, must not wait with it. Windows
//! gives a process about four seconds at logoff; one unanswered HTTP request takes longer.

use crate::audio::{AudioHandle, Waker};
use crate::widget::{HostCall, Rect, WidgetShell, WidgetState};
use sentinel_core::state::BlockReason;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often clicks are collected.
const POLL: Duration = Duration::from_millis(250);

/// For closing the call being recorded, once told to go.
const CLOSE_CALL: Duration = Duration::from_millis(2_000);

/// And then for uploading what there is time for. The rest uploads at the next start.
const LAST_UPLOAD: Duration = Duration::from_millis(1_200);

#[derive(Default)]
struct Mailbox {
    state: Option<WidgetState>,
    calls: Vec<HostCall>,
}

/// The widget as the agent's thread sees it.
#[derive(Clone, Default)]
pub struct WidgetLink {
    mail: Arc<Mutex<Mailbox>>,
}

impl WidgetLink {
    fn mail(&self) -> std::sync::MutexGuard<'_, Mailbox> {
        self.mail.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl WidgetShell for WidgetLink {
    fn post_state(&mut self, state: &WidgetState) -> anyhow::Result<()> {
        self.mail().state = Some(state.clone());
        Ok(())
    }
    fn drain_host_calls(&mut self) -> Vec<HostCall> {
        std::mem::take(&mut self.mail().calls)
    }
    // The person places the window, not the agent.
    fn set_position(&mut self, _: Rect) -> anyhow::Result<()> {
        Ok(())
    }
    fn position(&self) -> Rect {
        crate::widget::position::DEFAULT_RECT
    }
    fn show(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn hide(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Run the widget until the process has to end, and close the call being recorded.
///
/// An error means that the recording indicator is gone or that the agent's thread has
/// died. Either way this process must not go on; the service starts another.
pub fn run(
    widget: &mut dyn WidgetShell,
    link: &WidgetLink,
    audio: &AudioHandle,
    waker: &Waker,
    agent: JoinHandle<()>,
) -> anyhow::Result<()> {
    let why = loop {
        let state = link.mail().state.take();
        if let Some(state) = state {
            if let Err(e) = widget.post_state(&state) {
                break Err(e);
            }
        }
        let calls = widget.drain_host_calls();
        if !calls.is_empty() {
            let leaving = calls.contains(&HostCall::Shutdown);
            link.mail().calls.extend(calls);
            waker.wake();
            if leaving {
                break Ok(());
            }
        }
        if agent.is_finished() {
            break Err(anyhow::anyhow!("the agent's thread ended"));
        }
        std::thread::sleep(POLL);
    };
    if why.is_err() {
        link.mail().calls.push(HostCall::Shutdown);
        waker.wake();
    }
    if !audio.shut_down(BlockReason::Shutdown, CLOSE_CALL) {
        tracing::error!("the capture thread did not confirm that it stopped");
    }
    let deadline = Instant::now() + LAST_UPLOAD;
    while !agent.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    why
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Command;
    use crate::widget::HeadlessWidget;

    /// A capture thread that answers, and an agent thread stuck in a request.
    fn stuck() -> (AudioHandle, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
        let (audio, commands, _) = AudioHandle::scripted();
        let log = Arc::<Mutex<Vec<String>>>::default();
        let heard = log.clone();
        std::thread::spawn(move || {
            for cmd in commands {
                match cmd {
                    Command::Block { reason, done } => {
                        heard.lock().unwrap().push(format!("block {reason:?}"));
                        let _ = done.send(());
                    }
                    Command::Allow { .. } => heard.lock().unwrap().push("allow".into()),
                    Command::Configure(_) => {}
                }
            }
        });
        (audio, log, std::thread::spawn(|| std::thread::sleep(Duration::from_secs(60))))
    }

    #[test]
    fn logging_off_closes_the_call_even_while_the_agent_waits_for_the_network() {
        let (audio, log, agent) = stuck();
        let mut widget = HeadlessWidget::default();
        widget.pending_calls.push(HostCall::Shutdown);
        let began = Instant::now();
        run(&mut widget, &WidgetLink::default(), &audio, &Waker::default(), agent).unwrap();
        assert!(began.elapsed() < Duration::from_millis(3_500), "{:?}", began.elapsed());
        assert_eq!(*log.lock().unwrap(), ["block Shutdown"]);
        // The agent may come back from its request with a sign-in that has completed.
        audio.allow("uid-a");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(log.lock().unwrap().len(), 1, "nothing is recorded after this");
    }

    #[test]
    fn losing_the_recording_indicator_stops_the_recording() {
        struct Gone;
        impl WidgetShell for Gone {
            fn post_state(&mut self, _: &WidgetState) -> anyhow::Result<()> {
                anyhow::bail!("the window is gone")
            }
            fn drain_host_calls(&mut self) -> Vec<HostCall> {
                Vec::new()
            }
            fn set_position(&mut self, _: Rect) -> anyhow::Result<()> {
                Ok(())
            }
            fn position(&self) -> Rect {
                crate::widget::position::DEFAULT_RECT
            }
            fn show(&mut self) -> anyhow::Result<()> {
                Ok(())
            }
            fn hide(&mut self) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let (audio, log, agent) = stuck();
        let mut link = WidgetLink::default();
        link.post_state(&WidgetState::signed_out("")).unwrap();
        assert!(run(&mut Gone, &link, &audio, &Waker::default(), agent).is_err());
        assert_eq!(*log.lock().unwrap(), ["block Shutdown"]);
    }

    #[test]
    fn clicks_reach_the_agent_and_its_state_reaches_the_widget() {
        let (audio, _, _) = stuck();
        let mut widget = HeadlessWidget::default();
        widget.pending_calls.push(HostCall::SignIn);
        let mut link = WidgetLink::default();
        link.post_state(&WidgetState::signed_out("hello")).unwrap();
        let waker = Waker::default();
        // An agent thread that ends is an error, and the end of this test.
        let agent = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(50)));
        assert!(run(&mut widget, &link, &audio, &waker, agent).is_err());
        assert_eq!(widget.last_state.unwrap().message.as_deref(), Some("hello"));
        assert_eq!(link.drain_host_calls(), [HostCall::SignIn, HostCall::Shutdown]);
        assert!(waker.wait(Duration::ZERO));
    }
}
