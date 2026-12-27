//! Device-local desktop alerts. Only event types emitted by the native runtime
//! are offered in the preferences. Provider prompts and chat text stay private.
use crate::i18n::tr;
use super::{Mercury, Message, remote, ui};
use iced::{Element, Task, widget::{button, column, container, text}};
use serde::{Deserialize,Serialize};
use std::{io::Write, path::{Path, PathBuf}, sync::Mutex, time::{Duration, Instant}};

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind { All, Approval, Ready, Failed, Mute }
#[derive(Clone,Debug)]
pub(super) enum Action { Focus(bool), Set(Kind,bool), Test, Receipt(Result<(),String>,bool) }
#[derive(Clone,Serialize,Deserialize)]
#[serde(default)]
struct Prefs {enabled:bool,approval:bool,ready:bool,failed:bool,mute:bool}
impl Default for Prefs {fn default()->Self{Self{enabled:true,approval:true,ready:true,failed:true,mute:false}}}
impl Prefs {
    fn field(&mut self,kind:Kind)->&mut bool {
        match kind{Kind::All=>&mut self.enabled,Kind::Approval=>&mut self.approval,Kind::Ready=>&mut self.ready,Kind::Failed=>&mut self.failed,Kind::Mute=>&mut self.mute}
    }
}
pub(super) struct State {prefs:Prefs, focused:bool, feedback:Option<Result<String,String>>}
impl Default for State{fn default()->Self{Self{prefs:Prefs::default(),focused:true,feedback:None}}}
impl State{
    pub fn load(root:&Path)->Self{
        let mut state=Self::default();
        state.refresh(root);
        state
    }
    fn refresh(&mut self,root:&Path){
        match std::fs::File::open(root.join("desktop-notifications.json")){
            Ok(file)=>match serde_json::from_reader(file){Ok(p)=>self.prefs=p,Err(e)=>self.feedback=Some(Err(e.to_string()))},
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>self.prefs=Prefs::default(),
            Err(e)=>self.feedback=Some(Err(e.to_string())),
        }
    }
}
pub(super) fn refresh(app:&mut Mercury){
    if let Some(library)=&app.library{app.notifications.refresh(library.root());}
}
pub(super) fn focus(event:iced::Event,_:iced::event::Status,_:iced::window::Id)->Option<Message>{
    match event{
        iced::Event::Window(iced::window::Event::Focused)=>Some(Message::Notification(Action::Focus(true))),
        iced::Event::Window(iced::window::Event::Unfocused)=>Some(Message::Notification(Action::Focus(false))),
        _=>None,
    }
}
pub(super) fn on_event(app:&mut Mercury,event:&Message)->Task<Message>{
    match alert_for(app,event) { Some(body)=>send(body,app.notifications.prefs.mute,false), None=>Task::none() }
}
/// Refresh device preferences just before a background delivery on the current connection.
fn alert_for(app:&mut Mercury,event:&Message)->Option<&'static str>{
    let Message::Gateway(epoch,update)=event else {return None};
    if *epoch!=app.run_id || app.notifications.focused {return None;}
    if !matches!(update,remote::Update::Snapshot { .. })
        && !matches!(update,remote::Update::Event(frame) if frame["type"]=="message.complete") {return None;}
    refresh(app);
    let state=&app.notifications;
    if !state.prefs.enabled {return None;}
    let known:Vec<&str>=app.approvals.iter().map(|approval|approval.call.id.as_str()).collect();
    let body = alert(&state.prefs, &known, app.chat.generation, update)?;
    if let remote::Update::Event(frame) = update
        && frame["payload"]["code"] == "disk_full"
        && frame["payload"]["saved"] == false
        && matches!(frame["payload"]["status"].as_str(), Some("error" | "failed"))
    {
        let root = app.library.as_ref().map(|library| library.root()).unwrap_or(Path::new(""));
        return claim_disk_alert(root, app.chat.route_event_key(), Instant::now())
            .then(|| tr("Storage is full. The turn could not be saved."));
    }
    Some(body)
}

/// A single full volume can fail several chats at once. Share only the notification
/// cooldown in this process. Every terminal frame still reaches its own transcript.
fn claim_disk_alert(root: &Path, route: String, now: Instant) -> bool {
    static RECENT: Mutex<Vec<(PathBuf, String, Instant)>> = Mutex::new(Vec::new());
    let mut recent = RECENT.lock().unwrap_or_else(|error| error.into_inner());
    recent.retain(|(_, _, sent)| now.saturating_duration_since(*sent) < Duration::from_secs(30));
    if recent.iter().any(|(profile, key, _)| profile == root && *key == route) {
        return false;
    }
    recent.push((root.to_owned(), route, now));
    true
}
/// The alert a gateway update for the open chat calls for. Approvals arrive in snapshots; `known`
/// are the ones already shown. `current_generation` is the turn the chat is on.
fn alert(prefs:&Prefs,known:&[&str],current_generation:u64,update:&remote::Update)->Option<&'static str>{
    match update {
        remote::Update::Snapshot { fields: snapshot, .. } if prefs.approval => {
            let prompts=snapshot["prompts"].as_array().map(|prompts|prompts.iter().collect::<Vec<_>>())
                .unwrap_or_else(||snapshot.get("pending_approval").into_iter().collect());
            prompts.iter().filter_map(|prompt|prompt["prompt_id"].as_str().or(prompt["request_id"].as_str()))
                .any(|id|!known.contains(&id)).then_some(tr("Approval needed"))
        }
        remote::Update::Event(frame) if frame["type"]=="message.complete" => {
            // A routine's intentional silence finished no reply to announce.
            if frame["payload"]["silenced"]==true {return None;}
            // A terminal frame from an earlier turn is stale: the chat view does not settle it
            // (chat_view::update), so it must not announce a turn that is not on screen. A newer
            // turn's frame is not stale; the chat records it for the snapshot that follows.
            if remote::frame_generation(frame,current_generation)<current_generation {return None;}
            match remote::terminal_status(&frame["payload"])? {
                mercury_engine::Status::Complete if prefs.ready=>Some(tr("Response ready")),
                mercury_engine::Status::Failed(_) if prefs.failed=>Some(tr("Turn failed")),
                _=>None,
            }
        }
        _=>None,
    }
}
fn send(body:&'static str,mute:bool,test:bool)->Task<Message>{
    Task::perform(deliver(body,mute),move|r|Message::Notification(Action::Receipt(r,test)))
}
pub(super) fn update(app:&mut Mercury,action:Action)->Task<Message>{
    if matches!(&action,Action::Focus(_)|Action::Test){refresh(app);}
    let state=&mut app.notifications;
    match action{
        Action::Focus(on)=>state.focused=on,
        Action::Set(kind,on)=>{
            let Some(lib)=&app.library else{return Task::none()};
            let write=||->anyhow::Result<Prefs>{
                let path=lib.root().join("desktop-notifications.json");
                let lock=std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path.with_extension("lock"))?;
                fs2::FileExt::lock_exclusive(&lock)?;
                let mut prefs=match std::fs::File::open(&path) { Ok(f)=>serde_json::from_reader(f)?, Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Prefs::default(), Err(e)=>return Err(e.into()) };
                *prefs.field(kind)=on;
                let mut file=tempfile::NamedTempFile::new_in(lib.root())?;
                serde_json::to_writer_pretty(&mut file,&prefs)?; file.flush()?;file.as_file().sync_all()?;file.persist(path)?;
                Ok(prefs)
            };
            match write(){Ok(prefs)=>{state.prefs=prefs;state.feedback=None;},Err(e)=>state.feedback=Some(Err(e.to_string()))}
        }
        Action::Test=>if state.prefs.enabled{return send(tr("Notifications are working."),state.prefs.mute,true)},
        Action::Receipt(Err(e),_)=>state.feedback=Some(Err(e)),
        Action::Receipt(Ok(()),true)=>state.feedback=Some(Ok(tr("Test sent. Check Notification Centre if Focus is enabled.").into())),
        Action::Receipt(Ok(()),false)=>{}
    } Task::none()
}
pub(super) fn view(app:&Mercury)->Element<'_,Message>{
    let p=ui::palette(app.dark);
    let state=&app.notifications;
    let mut body=column![text(tr("OS notifications. Per device.")).size(13).color(p.muted)].spacing(16);
    let mut rows=Vec::new();
    for (kind,name,description,on) in [
        (Kind::All,tr("Enable notifications"),tr("Off silences every notification below."),state.prefs.enabled),
        (Kind::Approval,tr("Approval needed"),tr("A command is waiting for you to approve or reject it."),state.prefs.approval),
        (Kind::Ready,tr("Response ready"),tr("A turn finished while Mercury was in the background."),state.prefs.ready),
        (Kind::Failed,tr("Turn failed"),tr("Background turn errors."),state.prefs.failed),
        (Kind::Mute,tr("Mute notification sounds"),tr("Deliver OS notifications silently."),state.prefs.mute),
    ]{
        let enabled=state.prefs.enabled||matches!(kind,Kind::All|Kind::Mute);
        let control:Element<'_,Message>=if enabled {super::settings::switch(on,move|on|Message::Notification(Action::Set(kind,on)),app.dark)}
            else {container(text(tr("Off")).size(12).color(p.muted)).into()};
        rows.push(super::settings::card_row(name,description,control,app.dark));
    }
    body=body.push(super::settings::card(rows,app.dark));
    body=body.push(button(text(tr("Send test notification")).size(13)).on_press_maybe(state.prefs.enabled.then_some(Message::Notification(Action::Test))));
    if let Some(result)=&state.feedback{body=body.push(match result{Ok(s)=>text(s).color(p.muted),Err(s)=>text(s).color(iced::Color::from_rgb8(194,61,64))}.size(12));}
    super::settings::settings_content(body.into())
}
#[cfg(target_os="linux")]
type Notification<'a> = (&'static str, u32, &'static str, &'static str, &'a str, Vec<String>,
    std::collections::HashMap<&'static str, zbus::Variant<'static>>, i32);

#[cfg(target_os="linux")]
fn notification_payload(body: &str, mute: bool) -> Notification<'_> {
    use zbus::Variant;
    const ID: &str = "io.github.itsflownium.mercury";
    let hints = std::collections::HashMap::from([
        ("suppress-sound", Variant::from(mute)),
        ("desktop-entry", Variant::from(ID)),
    ]);
    ("Mercury", 0, ID, "Mercury", body, Vec::new(), hints, -1)
}

#[cfg(target_os="linux")]
async fn deliver(body:&str,mute:bool)->Result<(),String>{
    let connection=zbus::Connection::session().await.map_err(|e|e.to_string())?;
    let proxy=zbus::Proxy::new(&connection,"org.freedesktop.Notifications","/org/freedesktop/Notifications","org.freedesktop.Notifications").await.map_err(|e|e.to_string())?;
    let _:u32=proxy.call("Notify",&notification_payload(body,mute)).await.map_err(|e|e.to_string())?;
    Ok(())
}
#[cfg(target_os="windows")]
async fn deliver(body:&str,mute:bool)->Result<(),String>{
    const APP_ID:&str="io.github.itsflownium.mercury";
    let body=body.to_owned();
    tokio::task::spawn_blocking(move||{
        use std::{os::windows::ffi::OsStrExt,ffi::OsStr,ptr};
        use windows_sys::Win32::System::Registry::*;
        fn wide(s:&OsStr)->Vec<u16>{s.encode_wide().chain(Some(0)).collect()}
        // Reject malformed toast content before registering the app for this user.
        use windows::{Data::Xml::Dom::XmlDocument, UI::Notifications::{ToastNotification, ToastNotificationManager}, core::HSTRING};
        let escape=|t:&str|t.replace('&',"&amp;").replace('<',"&lt;").replace('>',"&gt;").replace('"',"&quot;");
        let audio=if mute {"<audio silent=\"true\"/>"} else {""};
        let xml=format!("<toast><visual><binding template=\"ToastGeneric\"><text>Mercury</text><text>{}</text></binding></visual>{audio}</toast>",escape(&body));
        let document=XmlDocument::new().map_err(|e|e.to_string())?;
        document.LoadXml(&HSTRING::from(xml.as_str())).map_err(|e|e.to_string())?;
        let mut key=ptr::null_mut();
        let app=wide(OsStr::new(&format!("Software\\Classes\\AppUserModelId\\{APP_ID}")));
        unsafe{
            let status=RegCreateKeyExW(HKEY_CURRENT_USER,app.as_ptr(),0,ptr::null(),REG_OPTION_NON_VOLATILE,KEY_SET_VALUE,ptr::null(),&mut key,ptr::null_mut());
            if status!=0{return Err(std::io::Error::from_raw_os_error(status as i32).to_string())}
            let name=wide(OsStr::new("DisplayName"));let value=wide(OsStr::new("Mercury"));
            let status=RegSetValueExW(key,name.as_ptr(),0,REG_SZ,value.as_ptr().cast(),(value.len()*2) as u32);
            RegCloseKey(key);
            if status!=0{return Err(std::io::Error::from_raw_os_error(status as i32).to_string())}
        }
        // A WinRT toast through the current `windows` crate (winrt-notification's windows 0.24
        // import library bound enclave APIs to vertdll.dll, which fails to load in a normal process).
        let show=||->windows::core::Result<()>{
            let toast=ToastNotification::CreateToastNotification(&document)?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
        };
        show().map_err(|e|e.to_string())
    }).await.map_err(|e|e.to_string())?
}
#[cfg(not(any(target_os="linux",target_os="windows",target_os="macos")))]
async fn deliver(_:&str,_:bool)->Result<(),String>{Err(tr("Native alerts are unavailable on this operating system.").into())}
#[cfg(target_os="macos")]
async fn deliver(body:&str,mute:bool)->Result<(),String>{
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSBundle,NSError,NSString};
    use objc2_user_notifications::{UNAuthorizationOptions as Options,UNMutableNotificationContent,UNNotificationRequest,UNNotificationSound,UNUserNotificationCenter};
    // Objective-C objects and blocks are created and registered in synchronous
    // scopes. Only the owned Rust channels cross suspension points.
    let (send,auth)=async_channel::bounded(1);
    unsafe{
        if NSBundle::mainBundle().bundleIdentifier().is_none(){return Err(tr("Open the packaged Mercury app to send macOS notifications.").into());}
        let callback=RcBlock::new(move|granted:Bool,error:*mut NSError|{
            let outcome=if let Some(err)=error.as_ref(){Err(err.localizedDescription().to_string())}else if granted.as_bool(){Ok(())}else{Err(tr("Allow Mercury notifications in macOS System Settings.").into())};
            let _=send.try_send(outcome);
        });
        UNUserNotificationCenter::currentNotificationCenter().requestAuthorizationWithOptions_completionHandler(Options::Alert|Options::Sound,&callback);
    }
    auth.recv().await.map_err(|_|tr("Notification authorization was interrupted"))??;
    let (send,delivered)=async_channel::bounded(1);
    unsafe{
        let content=UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str("Mercury"));content.setBody(&NSString::from_str(body));
        if !mute{content.setSound(Some(&UNNotificationSound::defaultSound()));}
        static NEXT:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
        let id=NSString::from_str(&format!("mercury.{}.{}",std::process::id(),NEXT.fetch_add(1,std::sync::atomic::Ordering::Relaxed)));
        let request=UNNotificationRequest::requestWithIdentifier_content_trigger(&id,&content,None);
        let callback=RcBlock::new(move|error:*mut NSError|{let _=send.try_send(error.as_ref().map_or(Ok(()),|e|Err(e.localizedDescription().to_string())));});
        UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request,Some(&callback));
    }
    delivered.recv().await.map_err(|_|tr("macOS did not acknowledge the notification"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(target_os = "linux")]
    #[test]
    fn native_notification_uses_desktop_identity_and_server_timeout() {
        use zbus::Variant;
        for mute in [false, true] {
            let payload = notification_payload("Response ready", mute);
            let message = zbus::Message::method_call("/org/freedesktop/Notifications", "Notify")
                .build(&payload).unwrap();
            assert_eq!(message.body().signature().to_string_no_parens(), "susssasa{sv}i");
            let (app, replaces, icon, title, body, actions, hints, timeout) = payload;
            assert_eq!((app, replaces, icon, title, body, timeout),
                ("Mercury", 0, "io.github.itsflownium.mercury", "Mercury", "Response ready", -1));
            assert!(actions.is_empty());
            assert_eq!(hints["desktop-entry"], Variant::from(icon));
            assert_eq!(hints["suppress-sound"], Variant::from(mute));
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn native_notification_reports_a_missing_session_bus() {
        // Only the child sees this impossible socket. Never contact the user's notification service.
        const OFFLINE: &str = "unix:path=/dev/null/notifications";
        if std::env::var("DBUS_SESSION_BUS_ADDRESS").as_deref() == Ok(OFFLINE) {
            assert!(deliver("Response ready", true).await.is_err());
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .env("DBUS_SESSION_BUS_ADDRESS", OFFLINE).output().unwrap();
        assert!(child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{}", String::from_utf8_lossy(&child.stderr));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn native_notification_rejects_invalid_xml_before_registration() {
        assert!(deliver("Invalid XML character \u{1}", true).await.is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_notification_requires_the_app_bundle() {
        assert_eq!(deliver("Response ready", true).await.unwrap_err(),
            "Open the packaged Mercury app to send macOS notifications.");
    }

    #[test]
    fn preferences_changed_in_another_window_apply_before_alerts_and_on_sync() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut first, _boot) = Mercury::new();
            let (mut second, _boot) = Mercury::new();
            let complete = Message::Gateway(second.run_id, remote::Update::Event(json!({
                "type":"message.complete", "payload":{"status":"complete"}
            })));
            let _ = update(&mut second, Action::Focus(false));
            second.notifications.feedback = Some(Ok("Existing feedback".into()));
            super::super::sync::tick(&mut second);
            assert!(iced_runtime::task::into_stream(on_event(&mut second, &complete)).is_some());

            let _ = update(&mut first, Action::Set(Kind::All, false));
            assert!(iced_runtime::task::into_stream(on_event(&mut second, &complete)).is_none(),
                "a disabled alert stays silent before the next sync tick");

            let _ = update(&mut first, Action::Set(Kind::All, true));
            let _ = update(&mut first, Action::Set(Kind::Mute, true));
            let _ = update(&mut first, Action::Set(Kind::Ready, false));
            super::super::sync::tick(&mut second);
            assert!(second.notifications.prefs.enabled && second.notifications.prefs.mute);
            assert!(!second.notifications.prefs.ready, "settings refresh without a catalog change");
            assert!(!second.notifications.focused, "refresh preserves this window's focus");
            assert_eq!(second.notifications.feedback, Some(Ok("Existing feedback".into())));
            assert!(iced_runtime::task::into_stream(on_event(&mut second, &complete)).is_none());

            let _ = update(&mut first, Action::Set(Kind::Ready, true));
            assert!(iced_runtime::task::into_stream(on_event(&mut second, &complete)).is_some(),
                "reenabling also applies before the next tick");
            assert!(second.notifications.prefs.mute, "the alert uses the shared sound preference");

            let _ = update(&mut first, Action::Set(Kind::All, false));
            assert!(iced_runtime::task::into_stream(update(&mut second, Action::Test)).is_none(),
                "a stale test button cannot bypass the disabled preference");
        });
    }

    #[test]
    fn load_distinguishes_saved_preferences_missing_preferences_and_io_errors() {
        let root = tempfile::tempdir().unwrap();
        let missing = State::load(root.path());
        assert!(missing.prefs.enabled && missing.feedback.is_none());
        let path = root.path().join("desktop-notifications.json");
        std::fs::write(&path, r#"{"enabled":false}"#).unwrap();
        assert!(!State::load(root.path()).prefs.enabled);
        #[cfg(unix)]
        {
            // A regular file used as the parent produces ENOTDIR.
            assert!(matches!(State::load(&path).feedback, Some(Err(_))));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _exclusive = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            assert!(matches!(State::load(root.path()).feedback, Some(Err(_))));
        }
    }

    #[test]
    fn alert_refresh_only_reads_preferences_for_current_unfocused_delivery_events() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let path = app
                .library
                .as_ref()
                .unwrap()
                .root()
                .join("desktop-notifications.json");
            std::fs::write(path, r#"{"mute":true}"#).unwrap();
            let epoch = app.run_id;
            for (focused, id, event, refresh) in [
                (true, epoch, remote::Update::snapshot(json!({})), false),
                (
                    false,
                    epoch.wrapping_add(1),
                    remote::Update::snapshot(json!({})),
                    false,
                ),
                (
                    false,
                    epoch,
                    remote::Update::Event(json!({"type":"message.delta"})),
                    false,
                ),
                (false, epoch, remote::Update::snapshot(json!({})), true),
                (
                    false,
                    epoch,
                    remote::Update::Event(json!({"type":"message.complete"})),
                    true,
                ),
            ] {
                app.notifications.focused = focused;
                app.notifications.prefs.mute = false;
                let _ = on_event(&mut app, &Message::Gateway(id, event));
                assert_eq!(app.notifications.prefs.mute, refresh);
            }
        });
    }

    #[test]
    fn gateway_approvals_and_finished_turns_raise_alerts() {
        let prefs=Prefs::default();
        let current=7;
        let snapshot=|prompts:serde_json::Value|remote::Update::snapshot(json!({"running":true,"prompts":prompts}));
        assert_eq!(alert(&prefs,&[],current,&snapshot(json!([{"prompt_id":"a"}]))),Some("Approval needed"));
        assert_eq!(alert(&prefs,&["a"],current,&snapshot(json!([{"prompt_id":"a"}]))),None,"an approval already shown is not announced again");
        assert_eq!(alert(&prefs,&["a"],current,&snapshot(json!([{"prompt_id":"a"},{"request_id":"b"}]))),Some("Approval needed"));
        assert_eq!(alert(&prefs,&[],current,&remote::Update::snapshot(json!({"pending_approval":{"request_id":"c"}}))),Some("Approval needed"));
        assert_eq!(alert(&prefs,&[],current,&snapshot(json!([]))),None);
        let done=|status:&str|remote::Update::Event(json!({"type":"message.complete","payload":{"status":status,"error":"boom"}}));
        assert_eq!(alert(&prefs,&[],current,&done("complete")),Some("Response ready"));
        assert_eq!(alert(&prefs,&[],current,&done("failed")),Some("Turn failed"));
        assert_eq!(alert(&prefs,&[],current,&done("interrupted")),None);
        assert_eq!(alert(&prefs,&[],current,&remote::Update::Event(json!({"type":"message.complete","payload":{"status":"complete","silenced":true}}))),None,"a silent routine is not announced");
        assert_eq!(alert(&prefs,&[],current,&remote::Update::Event(json!({"type":"message.delta","payload":{"text":"x"}}))),None);
        let subagent=|status:&str|remote::Update::Event(json!({"type":"subagent.progress","payload":{"id":"child","delegation_id":"delegate","goal":"Subtask","status":status,"task_index":0,"task_count":1}}));
        assert_eq!(alert(&prefs,&[],current,&subagent("completed")),None,"a subagent finishing is not this turn's completion");
        assert_eq!(alert(&prefs,&[],current,&subagent("failed")),None,"a subagent failure is not this turn's failure");
        let quiet=Prefs{approval:false,ready:false,failed:false,..Prefs::default()};
        assert_eq!(alert(&quiet,&[],current,&snapshot(json!([{"prompt_id":"a"}]))),None);
        assert_eq!(alert(&quiet,&[],current,&done("complete")),None);
        assert_eq!(alert(&quiet,&[],current,&done("failed")),None);
    }

    #[test]
    fn a_stale_turn_never_raises_a_completion_or_failure_alert() {
        let prefs=Prefs::default();
        let done=|generation:Option<u64>,status:&str|remote::Update::Event(match generation {
            Some(generation)=>json!({"type":"message.complete","execution_generation":generation,"payload":{"status":status,"error":"boom"}}),
            None=>json!({"type":"message.complete","payload":{"status":status,"error":"boom"}}),
        });
        assert_eq!(alert(&prefs,&[],12,&done(Some(11),"complete")),None,"an earlier turn's completion is stale");
        assert_eq!(alert(&prefs,&[],12,&done(Some(11),"failed")),None,"an earlier turn's failure is stale");
        assert_eq!(alert(&prefs,&[],12,&done(Some(12),"complete")),Some("Response ready"));
        assert_eq!(alert(&prefs,&[],12,&done(Some(12),"failed")),Some("Turn failed"));
        assert_eq!(alert(&prefs,&[],12,&done(Some(13),"complete")),Some("Response ready"),"a newer turn is not stale");
        assert_eq!(alert(&prefs,&[],12,&done(None,"complete")),Some("Response ready"),"a frame without a generation belongs to the current turn");
        let quiet=Prefs{ready:false,failed:false,..Prefs::default()};
        assert_eq!(alert(&quiet,&[],12,&done(Some(12),"complete")),None);
        assert_eq!(alert(&quiet,&[],12,&done(Some(12),"failed")),None);
    }

    #[test]
    fn disk_alerts_are_independent_per_profile_and_gateway_and_expire_without_sliding() {
        let home = tempfile::tempdir().unwrap();
        let a = home.path().join("a");
        let b = home.path().join("b");
        // Keep simulated expiry in the past so parallel tests cannot lose live claims.
        let now = Instant::now() - Duration::from_secs(31);
        assert!(claim_disk_alert(&a, "one".into(), now));
        assert!(claim_disk_alert(&b, "one".into(), now));
        assert!(claim_disk_alert(&a, "two".into(), now));
        assert!(!claim_disk_alert(&a, "one".into(), now + Duration::from_secs(29)));
        assert!(claim_disk_alert(&a, "one".into(), now + Duration::from_secs(30)));
    }

    #[test]
    fn only_deliverable_disk_failures_claim_the_background_alert() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.run_id = 4;
            app.chat.generation = 12;
            let failed = |generation: u64, code: &str| Message::Gateway(4, remote::Update::Event(json!({
                "type":"message.complete", "execution_generation":generation,
                "payload":{"status":"error","code":code,"error":"private details","saved":false}
            })));
            let full = failed(12, "disk_full");
            app.notifications.focused = true;
            assert_eq!(alert_for(&mut app, &full), None);
            app.notifications.focused = false;
            assert_eq!(alert_for(&mut app, &failed(11, "disk_full")), None);
            let _ = update(&mut app, Action::Set(Kind::Failed, false));
            assert_eq!(alert_for(&mut app, &full), None);
            let _ = update(&mut app, Action::Set(Kind::Failed, true));
            assert_eq!(alert_for(&mut app, &full), Some("Storage is full. The turn could not be saved."));
            assert_eq!(alert_for(&mut app, &failed(13, "disk_full")), None);
            assert_eq!(alert_for(&mut app, &failed(13, "storage_locked")), Some("Turn failed"));
            let saved = Message::Gateway(4, remote::Update::Event(json!({
                "type":"message.complete", "execution_generation":13,
                "payload":{"status":"error","code":"disk_full","saved":true}
            })));
            assert_eq!(alert_for(&mut app, &saved), Some("Turn failed"));
        });
    }

    /// The dispatch the desktop runs while it is in the background. Both frames arrive on the one
    /// connection; only the live turn may announce, and the preferences still decide.
    #[test]
    fn a_background_window_announces_only_this_connections_current_turn() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app,_boot)=crate::Mercury::new();
            app.run_id=4;
            app.chat.generation=12;
            app.notifications.focused=false;
            let done=|generation:u64,status:&str|Message::Gateway(4,remote::Update::Event(json!({
                "type":"message.complete","execution_generation":generation,
                "payload":{"status":status,"error":"boom"},
            })));
            assert_eq!(alert_for(&mut app,&done(11,"complete")),None,"an older frame in this connection announces nothing");
            assert_eq!(alert_for(&mut app,&done(11,"failed")),None,"an older frame's failure announces nothing either");
            assert_eq!(alert_for(&mut app,&done(12,"complete")),Some("Response ready"));
            let _ = update(&mut app, Action::Set(Kind::Ready, false));
            assert_eq!(alert_for(&mut app,&done(12,"complete")),None,"the preference still decides");
            let _ = update(&mut app, Action::Set(Kind::Ready, true));
            let _ = update(&mut app, Action::Set(Kind::Failed, false));
            assert_eq!(alert_for(&mut app,&done(12,"failed")),None,"the failure preference still decides");
            let _ = update(&mut app, Action::Set(Kind::Failed, true));
            app.notifications.focused=true;
            assert_eq!(alert_for(&mut app,&done(12,"complete")),None,"a focused window announces nothing");
            app.notifications.focused=false;
            let other=Message::Gateway(3,remote::Update::Event(json!({
                "type":"message.complete","execution_generation":12,"payload":{"status":"complete"},
            })));
            assert_eq!(alert_for(&mut app,&other),None,"another connection's frame is ignored");
            let approval=Message::Gateway(4,remote::Update::snapshot(json!({"running":true,"prompts":[{"prompt_id":"a","execution_generation":12}]})));
            assert_eq!(alert_for(&mut app,&approval),Some("Approval needed"),"approvals still announce");
        });
    }
}
