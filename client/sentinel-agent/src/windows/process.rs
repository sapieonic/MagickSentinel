//! Process-wide memory and scheduling requests. All of them are hints; failure of any is
//! a few megabytes or milliwatts, so none is reported.

use windows::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
use windows::Win32::System::SystemServices::{
    HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation,
    SetProcessWorkingSetSize, SetThreadPriority, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// Decommit the heap's free pages, then let the rest of the working set go. What the idle
/// loop touches comes straight back; the pages a call needed do not.
pub fn trim_memory() {
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    unsafe {
        let _ = HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some(std::ptr::from_ref(&info).cast()),
            std::mem::size_of_val(&info),
        );
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// EcoQoS. Unknown to Windows 10 before 1709, which refuses it.
pub fn set_economy(on: bool) {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            std::mem::size_of_val(&state) as u32,
        );
    }
}

/// The Windows session this process runs in.
pub fn session_id() -> u32 {
    let mut id = 0;
    unsafe {
        let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut id);
    }
    id
}

/// How long ago the keyboard or the mouse was last used in this session. 0 if Windows will
/// not say: somebody may be there.
pub fn input_idle_ms() -> u64 {
    let mut last =
        LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let ago = unsafe {
        if !GetLastInputInfo(&mut last).as_bool() {
            return 0;
        }
        // Both wrap after 49 days, and the input can be the later of the two.
        GetTickCount().wrapping_sub(last.dwTime) as i32
    };
    u64::try_from(ago).unwrap_or(0)
}

pub fn raise_thread_priority() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_says_when_the_input_was_last_used() {
        let first = super::input_idle_ms();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let second = super::input_idle_ms();
        // Either nobody touched it, or somebody did just now.
        assert!(second >= first + 250 || second <= 400, "{first} then {second}");
        assert!(second < i32::MAX as u64);
    }
}
