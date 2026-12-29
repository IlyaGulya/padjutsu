//! Run in isolation on a host without physical controllers. The virtual device
//! is local to SDL in this process and never posts system keyboard/mouse events.
use std::time::{Duration, Instant};

use padjutsu_gamepad::{Axis, Button, ControllerEvent, ControllerManager};
use sdl2::sys;

#[test]
#[ignore = "needs a live SDL backend with virtual joystick support and no physical devices"]
fn virtual_controller_reconnects_from_idle() {
    let manager = ControllerManager::new().unwrap();
    let rx = manager.subscribe();
    assert!(manager.controllers().is_empty());
    for _ in 0..2 {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(3);
        let receive = || rx.recv_deadline(deadline).expect("SDL event");
        // SAFETY: ControllerManager has initialized SDL. The test owns the
        // virtual device and the extra open reference until close/detach.
        let index = unsafe {
            sys::SDL_JoystickAttachVirtual(
                sys::SDL_JoystickType::SDL_JOYSTICK_TYPE_GAMECONTROLLER,
                6,
                15,
                0,
            )
        };
        assert!(index >= 0, "{}", sdl2::get_error());
        let ControllerEvent::Connected(info) = receive() else {
            panic!("missing connection")
        };
        eprintln!("connected in {:?}", start.elapsed());
        let joystick = unsafe { sys::SDL_JoystickOpen(index) };
        assert!(!joystick.is_null());
        let set_axis = |value| {
            assert_eq!(
                unsafe { sys::SDL_JoystickSetVirtualAxis(joystick, 0, value) },
                0
            )
        };
        let set_button = |down| {
            assert_eq!(
                unsafe { sys::SDL_JoystickSetVirtualButton(joystick, 0, down) },
                0
            )
        };
        for active in [true, false] {
            let start = Instant::now();
            set_axis(if active { 24000 } else { 0 });
            loop {
                if let ControllerEvent::AxisMotion {
                    id,
                    axis: Axis::LeftX,
                    value,
                } = receive()
                {
                    assert_eq!(id, info.id);
                    if (active && value > 0.5) || (!active && value == 0.0) {
                        break;
                    }
                }
            }
            eprintln!("axis active={active} in {:?}", start.elapsed());
            set_button(u8::from(active));
            loop {
                match receive() {
                    ControllerEvent::AxisMotion { .. } => continue,
                    ControllerEvent::ButtonPressed {
                        id,
                        button: Button::A,
                    } if active => assert_eq!(id, info.id),
                    ControllerEvent::ButtonReleased {
                        id,
                        button: Button::A,
                    } if !active => assert_eq!(id, info.id),
                    other => panic!("unexpected event {other:?}"),
                }
                break;
            }
        }
        unsafe { sys::SDL_JoystickClose(joystick) };
        assert_eq!(unsafe { sys::SDL_JoystickDetachVirtual(index) }, 0);
        // SDL2-compat may flush queued axis samples before removal.
        loop {
            match receive() {
                ControllerEvent::AxisMotion { id, .. } if id == info.id => continue,
                ControllerEvent::Disconnected(id) if id == info.id => break,
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert!(manager.controllers().is_empty());
        assert!(manager.axis_snapshots().is_empty());
    }
}
