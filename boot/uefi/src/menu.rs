use uefi::{
    boot::{self, EventType, TimerTrigger, Tpl},
    proto::console::text::{Color, Key, ScanCode},
    system,
};

const TIMEOUT_SECONDS: u64 = 5;

pub enum Choice {
    Try,
    Automatic,
    Exit,
}

pub fn choose() -> Choice {
    system::with_stdout(|output| {
        let _ = output.set_color(Color::LightMagenta, Color::Black);
        let _ = output.clear();
    });
    uefi::println!("BloodvioletOS Live");
    uefi::println!();
    let _ = system::with_stdout(|output| output.set_color(Color::LightRed, Color::Black));
    uefi::println!("  Enter   Try BloodvioletOS");
    let _ = system::with_stdout(|output| output.set_color(Color::LightGray, Color::Black));
    uefi::println!("  Esc     Exit to firmware");
    uefi::println!();
    uefi::println!("BloodvioletOS runs from memory. Disk tools are read-only.");
    let _ = system::with_stdout(|output| output.set_color(Color::Yellow, Color::Black));
    uefi::println!(
        "Live mode starts automatically in {} seconds.",
        TIMEOUT_SECONDS
    );
    let _ = system::with_stdout(|output| output.set_color(Color::LightGray, Color::Black));

    // This timer has no callback and is closed before exiting the loader or boot services.
    let Ok(timer) = (unsafe { boot::create_event(EventType::TIMER, Tpl::APPLICATION, None, None) })
    else {
        return Choice::Automatic;
    };
    let choice =
        if boot::set_timer(&timer, TimerTrigger::Relative(TIMEOUT_SECONDS * 10_000_000)).is_ok() {
            system::with_stdin(|input| {
                let Some(key_event) = input.wait_for_key_event() else {
                    return Choice::Automatic;
                };
                // Duplicate the handle for the wait array. The original is closed after the wait.
                let mut events = [unsafe { timer.unsafe_clone() }, key_event];
                while let Ok(1) = boot::wait_for_event(&mut events) {
                    match input.read_key() {
                        Ok(Some(Key::Printable(key))) if matches!(u16::from(key), 10 | 13) => {
                            return Choice::Try;
                        }
                        Ok(Some(Key::Special(ScanCode::ESCAPE))) => return Choice::Exit,
                        Err(_) => break,
                        _ => {}
                    }
                }
                Choice::Automatic
            })
        } else {
            Choice::Automatic
        };
    let _ = boot::close_event(timer);
    choice
}
