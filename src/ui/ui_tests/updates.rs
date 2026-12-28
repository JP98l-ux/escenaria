//! La ventana de actualización: cuándo aparece y qué decide el usuario.

use super::*;
use crate::update::{Release, Version};

fn release(version: &str) -> Release {
    Release {
        version: version.parse().unwrap(),
        notes: "## Novedades\n\n- **Una cosa** nueva\n- Otra [con enlace](https://example.com)".into(),
        signed: true,
    }
}

/// Simula la consulta y pinta un frame; devuelve si hay una ventana abierta.
fn check(cx: &mut TestAppContext, window: AnyWindowHandle, main: &Entity<MainView>, found: Option<Release>) -> bool {
    let updates = main.read_with(cx, |m, _| m.updates.clone());
    updates.update(cx, |u, cx| u.fake_check(found, window, cx));
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        frame(window, cx);
        window.has_active_dialog(cx)
    })
    .unwrap()
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, selector: &'static str) {
    let mut cx = gpui_kit::VisualTestContext::from_window(window, cx);
    cx.update(|window, cx| {
        frame(window, cx);
        frame(window, cx);
    });
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("sin {selector}"));
    cx.simulate_click(bounds.center(), gpui_kit::Modifiers::default());
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_new_version_is_offered_and_can_be_left_for_later(cx: &mut TestAppContext) {
    let (window, main) = open(cx);
    assert!(!check(cx, window, &main, None), "sin versión nueva no molesta");
    assert!(check(cx, window, &main, Some(release("99.0.0"))));
    click(cx, window, "update-later");
    let (dialog, pending) = cx
        .update_window(window, |_, window, cx| (window.has_active_dialog(cx), main.read(cx).updates.read(cx).pending(cx)))
        .unwrap();
    assert!(!dialog);
    assert_eq!(pending, Some("99.0.0".parse::<Version>().unwrap()), "sigue avisando la barra superior");
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn a_skipped_version_is_not_offered_again_but_the_next_one_is(cx: &mut TestAppContext) {
    let (window, main) = open(cx);
    assert!(check(cx, window, &main, Some(release("99.0.0"))));
    click(cx, window, "update-skip");
    assert_eq!(main.read_with(cx, |m, _| m.config.ui.skipped_update.clone()), "99.0.0");
    assert!(!check(cx, window, &main, Some(release("99.0.0"))));
    assert!(check(cx, window, &main, Some(release("99.0.1"))));
    main.update(cx, |m, _| m.engine.shutdown());
}

#[gpui_kit::test]
fn nothing_pops_up_during_a_recording(cx: &mut TestAppContext) {
    let mut config = test_config();
    config.output.record_dir = Config::path().parent().unwrap().to_string_lossy().into_owned();
    let (window, shell) = open_shell(cx, config);
    let main = shell.read_with(cx, |s, _| s.main().clone());
    let path = main.update(cx, |m, _| m.engine.start_record(&m.config).unwrap());
    assert!(!check(cx, window, &main, Some(release("99.0.0"))));
    let pending = cx.update(|cx| main.read(cx).updates.read(cx).pending(cx));
    assert!(pending.is_some(), "queda el aviso de la barra superior");
    main.update(cx, |m, _| {
        m.engine.stop_record();
        m.engine.wait_for_outputs();
        m.engine.shutdown();
    });
    let _ = std::fs::remove_file(path);
}
