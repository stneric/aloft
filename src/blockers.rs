//! KWin's idle timer only knows Wayland inhibitors. Apps that ask over D-Bus
//! end up in PowerDevil, and many games don't ask at all.

use gtk::{gio, glib};
use std::time::Duration;

const POLICY: &str = "org.kde.Solid.PowerManagement.PolicyAgent";
const KWIN: &str = "org.kde.KWin";
const REPORT_PATH: &str = "/de/eric_s/Aloft/Fullscreen";
const REPORT_IFACE: &str = "de.eric_s.Aloft.Fullscreen";
const REPORT_XML: &str = r#"<node><interface name="de.eric_s.Aloft.Fullscreen">
  <method name="Report"><arg type="b" direction="in"/></method>
</interface></node>"#;

/// what, who, why, mode, flags
type Inhibition = (String, String, String, String, u32);

/// Says why the screensaver should not start now, if there is a reason.
/// Desktops without PowerDevil or KWin never block.
pub async fn check(fullscreen: bool) -> Option<String> {
    let bus = gio::bus_get_future(gio::BusType::Session).await.ok()?;
    if let Some(who) = idle_inhibitor(&bus).await {
        return Some(format!("inhibited by {who}"));
    }
    if fullscreen && fullscreen_window(&bus).await == Some(true) {
        return Some("fullscreen window".into());
    }
    None
}

async fn call(
    bus: &gio::DBusConnection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    args: Option<glib::Variant>,
) -> Result<glib::Variant, glib::Error> {
    bus.call_future(
        Some(dest),
        path,
        iface,
        method,
        args.as_ref(),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        2000,
    )
    .await
}

async fn idle_inhibitor(bus: &gio::DBusConnection) -> Option<String> {
    let reply = call(
        bus,
        "org.kde.Solid.PowerManagement",
        "/org/kde/Solid/PowerManagement/PolicyAgent",
        "org.freedesktop.DBus.Properties",
        "Get",
        Some((POLICY, "ActiveInhibitions").into()),
    )
    .await
    .ok()?;
    let list = reply
        .child_value(0)
        .as_variant()?
        .get::<Vec<Inhibition>>()?;
    find_idle(list)
}

/// Music only inhibits "sleep" and must not count.
fn find_idle(list: Vec<Inhibition>) -> Option<String> {
    list.into_iter()
        .find(|i| i.0.split(':').any(|what| what == "idle"))
        .map(|i| i.1)
}

/// Wayland hides other apps' windows, but a KWin script can see them and
/// report back over D-Bus.
async fn fullscreen_window(bus: &gio::DBusConnection) -> Option<bool> {
    let node = gio::DBusNodeInfo::for_xml(REPORT_XML).ok()?;
    let iface = node.lookup_interface(REPORT_IFACE)?;
    let (tx, rx) = async_channel::bounded::<bool>(1);
    let registration = bus
        .register_object(REPORT_PATH, &iface)
        .method_call(move |_, _, _, _, _, params, invocation| {
            if let Some((v,)) = params.get::<(bool,)>() {
                let _ = tx.try_send(v);
            }
            invocation.return_value(None);
        })
        .build()
        .ok()?;
    let result = run_script(bus, &rx).await;
    let _ = bus.unregister_object(registration);
    if let Err(e) = &result {
        if crate::media::debug() {
            eprintln!("aloft: fullscreen check: {e}");
        }
    }
    result.ok()
}

async fn run_script(
    bus: &gio::DBusConnection,
    rx: &async_channel::Receiver<bool>,
) -> Result<bool, String> {
    let me = bus.unique_name().ok_or("no bus name")?;
    let script = format!(
        r#"const here = workspace.currentDesktop.id;
const found = workspace.windowList().some(w => w.fullScreen && w.normalWindow && !w.minimized
    && (w.desktops.length === 0 || w.desktops.some(d => d.id === here)));
callDBus("{me}", "{REPORT_PATH}", "{REPORT_IFACE}", "Report", found);
"#
    );
    let name = format!("aloft-fullscreen-{}", std::process::id());
    let file = glib::user_runtime_dir().join(format!("{name}.js"));
    std::fs::write(&file, script).map_err(|e| e.to_string())?;
    let result = async {
        let path = file.to_string_lossy().into_owned();
        let id = call(
            bus,
            KWIN,
            "/Scripting",
            "org.kde.kwin.Scripting",
            "loadScript",
            Some((path, name.as_str()).into()),
        )
        .await
        .map_err(|e| e.to_string())?
        .get::<(i32,)>()
        .filter(|id| id.0 >= 0)
        .ok_or("script not loaded")?
        .0;
        call(
            bus,
            KWIN,
            &format!("/Scripting/Script{id}"),
            "org.kde.kwin.Script",
            "run",
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
        match glib::future_with_timeout(Duration::from_secs(2), rx.recv()).await {
            Ok(Ok(v)) => Ok(v),
            _ => Err("no answer from KWin".to_string()),
        }
    }
    .await;
    let _ = call(
        bus,
        KWIN,
        "/Scripting",
        "org.kde.kwin.Scripting",
        "unloadScript",
        Some((name.as_str(),).into()),
    )
    .await;
    let _ = std::fs::remove_file(&file);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inhibition(what: &str, who: &str) -> Inhibition {
        (what.into(), who.into(), String::new(), "block".into(), 3)
    }

    #[test]
    fn only_idle_inhibitors_count() {
        assert_eq!(find_idle(vec![inhibition("sleep", "music")]), None);
        assert_eq!(
            find_idle(vec![inhibition("sleep", "music"), inhibition("idle", "firefox")]),
            Some("firefox".into())
        );
        assert_eq!(
            find_idle(vec![inhibition("sleep:idle", "mpv")]),
            Some("mpv".into())
        );
    }

    /// cargo test live_state -- --ignored --nocapture
    #[test]
    #[ignore = "needs a running Plasma session"]
    fn live_state() {
        glib::MainContext::new().block_on(async {
            let bus = gio::bus_get_future(gio::BusType::Session).await.unwrap();
            println!("idle inhibitor: {:?}", idle_inhibitor(&bus).await);
            let fs = fullscreen_window(&bus).await;
            println!("fullscreen: {fs:?}");
            assert!(fs.is_some(), "KWin did not answer");
        });
    }
}
