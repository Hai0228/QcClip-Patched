//! 屏幕截图：抓取鼠标所在显示器的当前画面。
//!
//! 实现走 DXGI 桌面复制（Desktop Duplication），而不是 GDI 的 BitBlt。
//! 原因：全屏独占游戏（例如英雄联盟的全屏模式）由显卡直接扫描输出，
//! GDI 拿到的往往是一张黑图；桌面复制读的是合成后的交换链内容，能拿到
//! 真实画面。代价是同一时刻桌面复制只允许一个客户端持有，若有别的录屏
//! 软件正在占用，会返回「暂不可用」。

/// 一帧抓取结果，像素按 BGRA 排列、自上而下逐行连续存放。
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[cfg(target_os = "windows")]
pub use windows_impl::capture_monitor_under_cursor;

#[cfg(not(target_os = "windows"))]
pub fn capture_monitor_under_cursor() -> Result<CapturedFrame, String> {
    Err("当前平台不支持屏幕截图".to_owned())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn captures_monitor_under_cursor() {
        let frame = capture_monitor_under_cursor().expect("桌面复制截图失败");
        assert!(frame.width > 0 && frame.height > 0, "截图为空");
        assert_eq!(
            frame.bgra.len(),
            frame.width as usize * frame.height as usize * 4,
            "像素缓冲长度与尺寸不匹配"
        );
        assert!(
            frame.bgra.iter().any(|byte| *byte != 0),
            "截图内容全为 0，可能没有拿到真实画面"
        );
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::CapturedFrame;
    use windows::core::Interface;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIAdapter, IDXGIDevice, IDXGIOutput, IDXGIOutput1, IDXGIResource, DXGI_ERROR_NOT_FOUND,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTPUT_DESC,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    /// 抓取鼠标所在显示器的一帧画面。
    pub fn capture_monitor_under_cursor() -> Result<CapturedFrame, String> {
        let mut cursor = POINT::default();
        // SAFETY: GetCursorPos 只写入我们提供的栈变量。
        unsafe { GetCursorPos(&mut cursor) }
            .map_err(|error| format!("读取鼠标位置失败：{error}"))?;

        // SAFETY: MonitorFromPoint 只读取 POINT，不接管所有权。
        let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_invalid() {
            return Err("找不到鼠标所在的显示器".to_owned());
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: info 已按契约设置 cbSize，GetMonitorInfoW 会填充该结构。
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return Err("读取显示器信息失败".to_owned());
        }
        let monitor_rect = info.rcMonitor;

        let (device, context) = create_device()?;
        let (output, output_rect) = find_output_for(&device, monitor_rect)
            .ok_or_else(|| "找不到对应的显示输出".to_owned())?;

        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|error| format!("显示输出不支持桌面复制：{error}"))?;
        // SAFETY: device 在调用期间存活；DuplicateOutput 会增加内部引用。
        let duplication = unsafe { output1.DuplicateOutput(&device) }.map_err(|error| {
            format!(
                "无法启动桌面复制（可能被录屏/投屏软件占用，或当前为受保护内容）：{error}"
            )
        })?;

        let mut frame_info = Default::default();
        let mut resource: Option<IDXGIResource> = None;
        let mut acquired = false;
        // 桌面复制在没有画面变化时不会返回新帧；启动后的头几帧也可能只是
        // 占位帧（LastPresentTime 为 0），必须等到带真实画面的帧再取。
        for attempt in 0..20 {
            // SAFETY: frame_info 与 resource 都是有效的栈变量。
            match unsafe { duplication.AcquireNextFrame(100, &mut frame_info, &mut resource) } {
                Ok(()) => {
                    let has_content = frame_info.LastPresentTime != 0 || attempt >= 10;
                    if has_content && resource.is_some() {
                        acquired = true;
                        break;
                    }
                    // SAFETY: 与成功的 AcquireNextFrame 成对释放。
                    let _ = unsafe { duplication.ReleaseFrame() };
                    resource = None;
                    if attempt >= 10 {
                        break;
                    }
                }
                Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(error) => {
                    return Err(format!("捕获画面失败：{error}"));
                }
            }
        }
        if !acquired {
            return Err("画面长时间没有更新，请重试".to_owned());
        }

        let result = read_frame(
            &device,
            &context,
            resource.as_ref(),
            output_rect,
            monitor_rect,
        );
        // SAFETY: 只要 AcquireNextFrame 成功，就必须成对调用 ReleaseFrame。
        let _ = unsafe { duplication.ReleaseFrame() };
        result
    }

    fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // SAFETY: 输出参数都是有效的局部变量；feature level 传 None 表示由系统选择。
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|error| format!("创建 D3D11 设备失败：{error}"))?;
        match (device, context) {
            (Some(device), Some(context)) => Ok((device, context)),
            _ => Err("创建 D3D11 设备失败：设备为空".to_owned()),
        }
    }

    fn find_output_for(
        device: &ID3D11Device,
        monitor_rect: windows::Win32::Foundation::RECT,
    ) -> Option<(IDXGIOutput, windows::Win32::Foundation::RECT)> {
        let dxgi_device: IDXGIDevice = device.cast().ok()?;
        // SAFETY: 只读取接口状态，不转移所有权。
        let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
        let mut index = 0;
        loop {
            // SAFETY: index 从 0 递增，越界时返回 DXGI_ERROR_NOT_FOUND。
            let output = match unsafe { adapter.EnumOutputs(index) } {
                Ok(output) => output,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => return None,
                Err(_) => return None,
            };
            index += 1;
            // SAFETY: GetDesc 写入局部结构。
            let Ok(desc): Result<DXGI_OUTPUT_DESC, _> = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if desc.AttachedToDesktop.as_bool()
                && rect_contains(desc.DesktopCoordinates, monitor_rect)
            {
                // 输出自己的桌面矩形要一起返回：副屏坐标不从 0 开始时，
                // 裁剪必须扣除输出原点，否则会把副屏裁成空图。
                return Some((output, desc.DesktopCoordinates));
            }
        }
    }

    fn rect_contains(
        outer: windows::Win32::Foundation::RECT,
        inner: windows::Win32::Foundation::RECT,
    ) -> bool {
        outer.left <= inner.left
            && outer.top <= inner.top
            && outer.right >= inner.right
            && outer.bottom >= inner.bottom
    }

    fn read_frame(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        resource: Option<&IDXGIResource>,
        output_rect: windows::Win32::Foundation::RECT,
        monitor_rect: windows::Win32::Foundation::RECT,
    ) -> Result<CapturedFrame, String> {
        let resource = resource.ok_or_else(|| "捕获画面失败：帧资源为空".to_owned())?;
        let texture: ID3D11Texture2D = resource
            .cast()
            .map_err(|error| format!("捕获画面失败：{error}"))?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: desc 是有效的可写结构。
        unsafe { texture.GetDesc(&mut desc) };

        // 复制到 CPU 可读的暂存纹理。
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: 描述合法，输出参数为局部变量。
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|error| format!("创建暂存纹理失败：{error}"))?;
        let staging = staging.ok_or_else(|| "创建暂存纹理失败：纹理为空".to_owned())?;

        let source: ID3D11Resource = texture
            .cast()
            .map_err(|error| format!("捕获画面失败：{error}"))?;
        let target: ID3D11Resource = staging
            .cast()
            .map_err(|error| format!("捕获画面失败：{error}"))?;
        // SAFETY: 两个纹理格式一致，尺寸相同。
        unsafe { context.CopyResource(Some(&target), Some(&source)) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mapped_ptr: *mut D3D11_MAPPED_SUBRESOURCE = &mut mapped;
        // SAFETY: 暂存纹理以 MAP_READ 方式映射，映射期间不能用于渲染。
        unsafe { context.Map(Some(&target), 0, D3D11_MAP_READ, 0, Some(mapped_ptr)) }
            .map_err(|error| format!("读取画面数据失败：{error}"))?;

        // 输出覆盖范围可能比显示器大（多屏合并或副屏），按显示器矩形裁剪时
        // 要先扣除输出自身的桌面原点。
        let out_width = desc.Width as i64;
        let out_height = desc.Height as i64;
        let dx = monitor_rect.left as i64 - output_rect.left as i64;
        let dy = monitor_rect.top as i64 - output_rect.top as i64;
        let left = dx.clamp(0, out_width);
        let top = dy.clamp(0, out_height);
        let right = (dx + (monitor_rect.right - monitor_rect.left) as i64).clamp(left, out_width);
        let bottom = (dy + (monitor_rect.bottom - monitor_rect.top) as i64).clamp(top, out_height);
        let width = (right - left).max(0);
        let height = (bottom - top).max(0);
        if width == 0 || height == 0 {
            // SAFETY: 与上面的 Map 成对出现。
            unsafe { context.Unmap(Some(&target), 0) };
            return Err("捕获区域为空".to_owned());
        }

        let row_pitch = mapped.RowPitch as usize;
        let row_bytes = width as usize * 4;
        let mut bgra = vec![0u8; row_bytes * height as usize];
        // SAFETY: 依据 RowPitch 与裁剪矩形在映射内存内逐行读取，不越界。
        unsafe {
            let base = mapped.pData as *const u8;
            for row in 0..height as usize {
                let src = base.add((top as usize + row) * row_pitch + left as usize * 4);
                let dst = bgra.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(src, dst, row_bytes);
            }
        }
        // SAFETY: 与上面的 Map 成对出现。
        unsafe { context.Unmap(Some(&target), 0) };

        Ok(CapturedFrame {
            width: width as u32,
            height: height as u32,
            bgra,
        })
    }
}
