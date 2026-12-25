//! Messages to the user, shown while everything else goes on.

#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::NSAlert;
#[cfg(target_os = "macos")]
use objc2_foundation::MainThreadMarker;
use tauri::AppHandle;

#[cfg(target_os = "macos")]
use crate::{alert, window};

/// Show a message with an "OK" button and wait until it is closed.
#[cfg(target_os = "macos")]
pub(crate) async fn tell(app: &AppHandle, title: &str, message: &str) {
    show(app, title, message, None, &["OK"], alert::new).await;
}

/// Ask something with two buttons; true when the first one was pressed.
#[cfg(target_os = "macos")]
pub(crate) async fn ask(app: &AppHandle, title: &str, message: &str, yes: &str, no: &str) -> bool {
    ask_with_link(app, title, message, None, yes, no).await
}

/// [`ask`] with a link below the message: its text and its address.
#[cfg(target_os = "macos")]
pub(crate) async fn ask_with_link(
    app: &AppHandle,
    title: &str,
    message: &str,
    link: Option<(&str, &str)>,
    yes: &str,
    no: &str,
) -> bool {
    show(app, title, message, link, &[yes, no], alert::new).await
}

/// [`ask`] something that comes by itself and that a key must not answer: the
/// user may be typing when it appears.
#[cfg(target_os = "macos")]
pub(crate) async fn ask_out_of_the_blue(
    app: &AppHandle,
    title: &str,
    message: &str,
    yes: &str,
    no: &str,
) -> bool {
    show(
        app,
        title,
        message,
        None,
        &[yes, no],
        alert::without_default,
    )
    .await
}

/// Ask something with two buttons; true when the first one was pressed.
#[cfg(target_os = "windows")]
pub(crate) async fn ask(_app: &AppHandle, title: &str, message: &str, yes: &str, no: &str) -> bool {
    use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};
    let answer = AsyncMessageDialog::new()
        .set_title(title)
        .set_description(message)
        .set_buttons(MessageButtons::OkCancelCustom(yes.into(), no.into()))
        .show()
        .await;
    answer == MessageDialogResult::Custom(yes.into())
}

/// Show a message on the window in front, or by itself if there is none; true
/// when the first button was pressed.
#[cfg(target_os = "macos")]
async fn show(
    app: &AppHandle,
    title: &str,
    message: &str,
    link: Option<(&str, &str)>,
    buttons: &[&str],
    alert: fn(MainThreadMarker, &str, &str, &[&str]) -> Retained<NSAlert>,
) -> bool {
    let (sender, answer) = tokio::sync::oneshot::channel();
    let title = title.to_owned();
    let message = message.to_owned();
    let link = link.map(|(text, url)| (text.to_owned(), url.to_owned()));
    let buttons: Vec<String> = buttons.iter().map(ToString::to_string).collect();
    let handle = app.clone();
    let shown = app.run_on_main_thread(move || {
        let mtm = MainThreadMarker::new().expect("Tauri runs this on the main thread");
        let buttons: Vec<&str> = buttons.iter().map(String::as_str).collect();
        let alert = alert(mtm, &title, &message, &buttons);
        if let Some((text, url)) = link {
            alert::add_link(&alert, &text, &url);
        }
        let answer = move |yes| {
            let _ = sender.send(yes);
        };
        match window::front(&handle).and_then(|window| window::ns_window(&window).ok()) {
            Some(window) => alert::show_on(&alert, &window, answer),
            None => answer(alert::run(&alert)),
        }
    });
    if let Err(e) = shown {
        tracing::warn!(target: "hook", "[dialog] could not be shown: {e}");
    }
    answer.await.unwrap_or(false)
}
