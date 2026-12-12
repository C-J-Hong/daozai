//! 「关于」页的数据目录卡片：默认目录、自定义目录、留有旧数据、已安排迁移、环境变量指定。
use super::*;
use crate::data_location::{Moving, Phase, Status};

fn status(dir: &str, default_dir: &str, moving: Option<Moving>, last_error: Option<&str>) -> Status {
    Status {
        dir: dir.into(),
        default_dir: default_dir.into(),
        env_override: false,
        moving,
        last_error: last_error.map(str::to_owned),
        previous: Vec::new(),
    }
}

/// 打开设置的「关于」页，返回设置窗口里出现的所有文字。
fn about_texts(h: &mut H) -> Vec<String> {
    h.app.open_settings();
    h.app.settings_tab = 9;
    h.ctx.set_embed_viewports(false);
    let captured = std::sync::Arc::new(Mutex::new(None));
    let capture = captured.clone();
    egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
        let id = viewport.ids.this;
        let raw = egui::RawInput {
            viewport_id: id,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(740.0, 1180.0))),
            viewports: std::iter::once((id, egui::ViewportInfo::default())).collect(),
            ..Default::default()
        };
        *capture.lock().unwrap() = Some(ctx.run(raw, |ctx| (viewport.viewport_ui_cb)(ctx)));
    });
    for _ in 0..3 {
        let _ = h.ctx.run(Default::default(), |ctx| h.app.settings_ui(ctx, false));
    }
    assert_eq!(h.app.settings_tab, 9, "绘制「关于」页不应自行跳转");
    let frame = captured.lock().unwrap().take().unwrap();
    frame
        .shapes
        .iter()
        .filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
            _ => None,
        })
        .collect()
}

fn has(texts: &[String], text: &str) -> bool {
    texts.iter().any(|found| found == text)
}

/// 选了还留着旧数据的目录时显示在卡片里的提示，用来导出画面。
const REFUSED: &str = "这个文件夹里还留着上次迁出的旧数据。岛仔不删除旧数据，请先打开它，把里面的内容删除或移走，然后再迁移：D:\\DaozaiData";

#[test]
fn about_page_shows_the_data_folder_and_the_actions_for_its_state() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let default_dir = r"C:\Users\Me\AppData\Roaming\Daozai";
    let custom = r"D:\DaozaiData";
    // 默认目录：显示当前目录，可以打开和更改，没有「恢复默认」和旧数据。
    let mut h = H::new();
    h.app.data_dir_preview = Some(status(default_dir, default_dir, None, None));
    let texts = about_texts(&mut h);
    assert!(has(&texts, &format!("当前：{default_dir}")));
    assert!(has(&texts, "打开本地数据目录"));
    assert!(has(&texts, "更改数据目录…"));
    assert!(!has(&texts, "恢复默认目录"));
    assert!(!has(&texts, "立即重启"));
    assert!(!has(&texts, "打开旧目录"), "没有旧数据时不显示「打开旧目录」");
    assert!(!texts.iter().any(|found| found.starts_with("旧数据：")));
    // 自定义目录：多出「恢复默认目录」。
    h.app.data_dir_preview = Some(status(custom, default_dir, None, None));
    let texts = about_texts(&mut h);
    assert!(has(&texts, &format!("当前：{custom}")));
    assert!(has(&texts, "更改数据目录…"));
    assert!(has(&texts, "恢复默认目录"));
    // 迁移之后：旧数据留在原处，显示位置，可以打开，由用户自己决定要不要删。
    let mut kept = status(custom, default_dir, None, None);
    kept.previous = vec![default_dir.into()];
    h.app.data_dir_preview = Some(kept);
    let texts = about_texts(&mut h);
    assert!(has(&texts, &format!("当前：{custom}")));
    assert!(has(&texts, &format!("旧数据：{default_dir}")));
    assert!(has(&texts, "打开旧目录"));
    assert!(has(&texts, "打开本地数据目录"));
    let joined = texts.join("\n");
    assert!(joined.contains("岛仔不会删除它"), "要说明旧数据由用户自己处理：{joined}");
    assert!(joined.contains("清空"), "要说明迁回旧目录前需要先清空：{joined}");
    // 连续迁移多次：只显示最近的一次，更早的标出数量，不逐行列出。
    let mut several = status(custom, default_dir, None, None);
    several.previous = vec![default_dir.into(), r"D:\Older".into()];
    h.app.data_dir_preview = Some(several);
    let texts = about_texts(&mut h);
    assert!(has(&texts, &format!("旧数据：{default_dir}（另有 1 处）")));
    assert!(!has(&texts, r"旧数据：D:\Older"), "更早的不逐行显示");
    h.app.data_dir_preview = Some(status(custom, default_dir, None, None));
    // 更改被拒绝：原因直接显示在卡片里。浮层提示在桌面顶部的岛仔条上，在设置窗口里操作时看不到。
    h.app.data_dir_note = Some(("请先把旧数据清空".into(), true));
    let texts = about_texts(&mut h);
    assert!(has(&texts, "请先把旧数据清空"), "拒绝的原因要显示在卡片里");
    h.app.data_dir_note = None;
    // 已安排迁移：显示目标目录，可以立即重启或取消，不能再次更改。
    let moving = Some(Moving { phase: Phase::Plan, to: custom.into() });
    h.app.data_dir_preview = Some(status(default_dir, default_dir, moving, Some("目标磁盘空间不够")));
    let texts = about_texts(&mut h);
    assert!(has(&texts, &format!("当前：{default_dir}")));
    assert!(has(&texts, &format!("迁移到：{custom}")));
    assert!(has(&texts, "打开本地数据目录"));
    assert!(has(&texts, "立即重启"));
    assert!(has(&texts, "取消更改"));
    assert!(!has(&texts, "更改数据目录…"));
    assert!(!has(&texts, "恢复默认目录"));
    let joined = texts.join("\n");
    assert!(joined.contains("目标磁盘空间不够"), "上次迁移失败的原因要显示出来");
    // 环境变量指定：只说明情况，不能在这里更改。
    h.app.data_dir_preview = Some(Status { env_override: true, ..status(default_dir, default_dir, None, None) });
    let texts = about_texts(&mut h);
    assert!(has(&texts, "打开本地数据目录"));
    assert!(texts.join("\n").contains("DAOZAI_DATA_DIR"));
    for button in ["更改数据目录…", "恢复默认目录", "立即重启", "取消更改"] {
        assert!(!has(&texts, button), "环境变量指定时不该有「{button}」");
    }
}

/// 运行：设置 DAOZAI_DATA_LOCATION_PREVIEW 后执行
/// `cargo test data_folder_gallery -- --ignored`，导出「关于」页各状态的画面。
#[test]
#[ignore="按需导出「关于」页数据目录卡片：DAOZAI_DATA_LOCATION_PREVIEW=目录"]
fn data_folder_gallery() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let dest = std::path::PathBuf::from(std::env::var_os("DAOZAI_DATA_LOCATION_PREVIEW").expect("需要指定导出目录"));
    std::fs::create_dir_all(&dest).unwrap();
    let default_dir = r"C:\Users\Me\AppData\Roaming\Daozai";
    let custom = r"D:\DaozaiData";
    let mut leftover = status(custom, default_dir, None, None);
    leftover.previous = vec![default_dir.into()];
    let mut several = status(custom, default_dir, None, None);
    several.previous = vec![default_dir.into(), r"D:\Older".into()];
    let states: Vec<(&str, Status)> = vec![
        ("data-folder-default", status(default_dir, default_dir, None, None)),
        ("data-folder-custom", status(custom, default_dir, None, None)),
        ("data-folder-leftover", leftover),
        ("data-folder-several", several),
        ("data-folder-refused", status(custom, default_dir, None, None)),
        (
            "data-folder-pending",
            status(
                default_dir,
                default_dir,
                Some(Moving { phase: Phase::Plan, to: custom.into() }),
                Some("目标磁盘空间不够，迁移需要大约 12.3 GB 的可用空间。"),
            ),
        ),
        ("data-folder-env", Status { env_override: true, ..status(default_dir, default_dir, None, None) }),
        (
            "data-folder-long-path",
            status(
                r"D:\一个很长很长的文件夹名称\用来检查路径太长时会不会正常换行\DaozaiData",
                default_dir,
                None,
                None,
            ),
        ),
    ];
    for (name, status) in states {
        for theme in [crate::settings_theme::SettingsTheme::Dark, crate::settings_theme::SettingsTheme::Light] {
            let mut h = H::new();
            h.app.settings.settings_theme = theme;
            h.app.settings_tab = 9;
            h.app.data_dir_preview = Some(status.clone());
            h.app.data_dir_note = (name == "data-folder-refused").then(|| (REFUSED.to_owned(), true));
            h.app.open_settings();
            h.ctx.set_embed_viewports(false);
            let size = egui::vec2(740.0, 620.0);
            let scale = 1.5;
            let mut raster = crate::preview_raster::Raster::new((size.x * scale) as usize, (size.y * scale) as usize);
            for frame in 0..4 {
                let children = std::sync::Arc::new(Mutex::new(Vec::new()));
                let capture = children.clone();
                h.t += 0.02;
                let time = h.t;
                egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
                    let id = viewport.ids.this;
                    let raw = egui::RawInput {
                        viewport_id: id,
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                        time: Some(time),
                        viewports: std::iter::once((
                            id,
                            egui::ViewportInfo { native_pixels_per_point: Some(scale), ..Default::default() },
                        ))
                        .collect(),
                        ..Default::default()
                    };
                    let out = ctx.run(raw, |ctx| (viewport.viewport_ui_cb)(ctx));
                    capture.lock().unwrap().push((id, out));
                });
                let root = h.ctx.run(egui::RawInput { time: Some(time), ..Default::default() }, |ctx| h.app.settings_ui(ctx, false));
                raster.update_textures(&root.textures_delta);
                let children = std::mem::take(&mut *children.lock().unwrap());
                for (_, out) in &children {
                    raster.update_textures(&out.textures_delta);
                }
                let out = &children
                    .iter()
                    .find(|(id, _)| *id == egui::ViewportId::from_hash_of("daozai-settings"))
                    .unwrap()
                    .1;
                if frame == 3 {
                    raster.buf.fill([0.10, 0.10, 0.11, 1.0]);
                    raster.draw(&h.ctx.tessellate(out.shapes.clone(), out.pixels_per_point), out.pixels_per_point);
                    let mut rgba = Vec::new();
                    raster.to_rgba8(&mut rgba);
                    let file = dest.join(format!(
                        "{name}-{}.png",
                        if theme == crate::settings_theme::SettingsTheme::Dark { "dark" } else { "light" }
                    ));
                    image::save_buffer(&file, &rgba, (size.x * scale) as u32, (size.y * scale) as u32, image::ColorType::Rgba8)
                        .unwrap();
                }
                for (_, out) in &children {
                    raster.free_textures(&out.textures_delta);
                }
            }
        }
    }
}
