//! 全局截图：抓取鼠标所在显示器，写入剪贴板，再由剪贴板监听收进历史。

use gpui::App;

use crate::platform::{clipboard, screenshot};

/// 执行一次截图。成功时图片进入剪贴板与 QcClip 历史，并用通知反馈结果。
///
/// 抓屏要等桌面复制给出带画面的帧，可能花上百毫秒，所以整段放到后台执行，
/// 避免按下快捷键时卡住界面。
pub fn capture_screen(cx: &mut App) {
    let capture = cx.background_executor().spawn(async {
        screenshot::capture_monitor_under_cursor().and_then(|frame| {
            clipboard::set_captured_image_to_clipboard(frame.width, frame.height, &frame.bgra)
                .map(|()| (frame.width, frame.height))
        })
    });
    cx.spawn(async move |cx| {
        let result = capture.await;
        cx.update(|cx| report(result, cx));
    })
    .detach();
}

/// 把已经抓好的画面（区域截图的裁切结果）写入剪贴板并给出反馈。
///
/// 写入剪贴板时不登记写入抑制，剪贴板监听会把它收进历史。
pub(crate) fn publish_capture(width: u32, height: u32, bgra: &[u8], cx: &mut App) {
    let result = clipboard::set_captured_image_to_clipboard(width, height, bgra)
        .map(|()| (width, height));
    report(result, cx);
}

/// 截图流程失败时的统一提示。
pub(crate) fn publish_failure(error: String, cx: &mut App) {
    report(Err(error), cx);
}

fn report(result: Result<(u32, u32), String>, cx: &mut App) {
    use crate::windows::notification::{NotificationLevel, NotificationService};

    let translator = crate::i18n::translator(cx);
    let (title, detail, level) = match result {
        Ok((width, height)) => (
            translator.translate("notification.screenshot.success.title"),
            translator.translate_with_args(
                "notification.screenshot.success.detail",
                &[
                    ("width", width.to_string()),
                    ("height", height.to_string()),
                ],
            ),
            NotificationLevel::Success,
        ),
        Err(error) => {
            tracing::error!("截图失败：{error}");
            (
                translator.translate("notification.screenshot.failed.title"),
                error,
                NotificationLevel::Error,
            )
        }
    };
    NotificationService::show_message_for(
        crate::config::NotificationKind::FeatureStatus,
        title,
        detail,
        level,
        cx,
    );
    crate::services::sound::play(crate::services::sound::SoundEvent::Copy);
}
