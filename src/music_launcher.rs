//! 音乐页空闲时，按固定顺序显示 Windows 应用列表中实际存在的播放器。
use crate::app::Cmd;
use crate::paint::{self, Card, H};
use crate::theme::{self, W};
use eframe::egui::{self, Color32};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

pub(crate) const PLAYERS: [&str; 8] = [
    "网易云音乐", "QQ音乐", "汽水音乐", "酷狗音乐", "酷我音乐", "波点音乐", "Apple Music", "Spotify",
];

fn player_index(id: &str) -> Option<usize> {
    // 只认完整应用标识或主程序文件名，避免把卸载器、更新器当成播放器。
    let name = id.rsplit('\\').next()?.to_ascii_lowercase();
    Some(match name.as_str() {
        "cloudmusic.exe" => 0,
        "tencent.qqmusic" | "qqmusic.exe" => 1,
        "com.soda.music" | "sodamusic.exe" | "sodamusiclauncher.exe" => 2,
        "kugou" | "kugou.exe" => 3,
        "kwmusic.exe" => 4,
        "bodian_pc.exe" => 5,
        "appleinc.applemusicwin_nzyj5cx40ttqa!app" | "applemusic.exe" => 6,
        "spotify" | "spotifymusic" | "spotify.exe" | "spotifyab.spotifymusic_zpdnekdrzrea0!spotify" => 7,
        _ => return None,
    })
}

struct Player {
    index: usize,
    target: PathBuf,
    icon: Option<egui::TextureHandle>,
}

#[derive(Default)]
pub(crate) struct Launcher {
    players: Vec<Player>,
    pending: Option<mpsc::Receiver<Vec<Player>>>,
    scanned: Option<Instant>,
}

#[cfg(windows)]
fn discover(ctx: &egui::Context) -> Vec<Player> {
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem,
        KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN_PARENTRELATIVEPARSING};

    unsafe fn enumerate(ctx: &egui::Context) -> windows::core::Result<Vec<Player>> {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut players = Vec::new();
        loop {
            let mut slot = [None];
            items.Next(&mut slot, None)?;
            let Some(item) = slot[0].take() else { break };
            let Ok(raw) = item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING) else { continue };
            let id = raw.to_string();
            CoTaskMemFree(Some(raw.0.cast()));
            let Ok(id) = id else { continue };
            let Some(index) = player_index(&id) else { continue };
            if players.iter().any(|p: &Player| p.index == index) { continue; }
            let target = PathBuf::from(format!(r"shell:AppsFolder\{id}"));
            let icon = crate::icons::app_icon(&target).map(|image| {
                ctx.load_texture(PLAYERS[index], image, egui::TextureOptions::LINEAR)
            });
            players.push(Player { index, target, icon });
        }
        players.sort_by_key(|p| p.index);
        Ok(players)
    }

    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() { return Vec::new(); }
        let players = enumerate(ctx).unwrap_or_default();
        CoUninitialize();
        players
    }
}

impl Launcher {
    #[cfg(windows)]
    fn update(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(players) => self.players = players,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
            self.pending = None;
        }
        if self.scanned.is_some_and(|t| t.elapsed().as_secs() < 300) { return; }
        self.scanned = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.pending = Some(rx);
        let _ = std::thread::Builder::new().name("music-apps".into()).spawn(move || {
            let _ = tx.send(discover(&ctx));
            ctx.request_repaint();
        });
    }

    pub(crate) fn draw(&mut self, c: &Card, cmds: &mut Vec<Cmd>) {
        #[cfg(windows)]
        if c.live && !cfg!(test) { self.update(c.ui.ctx()); }

        let center = crate::app::PW / 2.0;
        if self.players.is_empty() {
            paint::note(c,center,47.0,23.0,theme::GRAY);
            c.text(center,78.0,crate::tr!("暂无音乐", "No music playing"),14.0,W::Bold,theme::WHITE,H::Center);
            if self.pending.is_none() {
                let (button,card)=paint::capsule(c,center-58.0,91.0,116.0,26.0,"music-all",theme::BTN,theme::BTN_HOVER);
                card.text(center,108.0,crate::tr!("打开应用列表", "Browse apps"),11.5,W::Semibold,theme::WHITE,H::Center);
                if button.clicked() { cmds.push(Cmd::Open(PathBuf::from("shell:AppsFolder"))); }
            }
            return;
        }
        let title = crate::tr!("打开音乐应用", "Open a music app");
        let left = center - (c.text_w(title,14.0,W::Bold)+22.0)/2.0;
        paint::note(c,left+7.0,47.0,15.0,Color32::from_rgb(255,125,160));
        c.text(left+22.0,52.0,title,14.0,W::Bold,theme::WHITE,H::Left);
        let count = self.players.len() as f32;
        let step = (344.0/count).min(80.0);
        for (i,player) in self.players.iter().enumerate() {
            let name = PLAYERS[player.index];
            let x = center + (i as f32-(count-1.0)/2.0)*step;
            let w = step-2.0;
            let r = c.hit(x-w/2.0,62.0,w,65.0,("music-app",player.index))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let (hover,press) = c.hover_t(&r);
            let card = c.scaled(x,94.5,1.0-0.07*press);
            if hover>0.0 || r.has_focus() {
                card.faded(if r.has_focus(){1.0}else{hover}).fill(x-w/2.0,62.0,w,65.0,10.0,theme::BTN);
            }
            let y = 85.0-1.5*hover;
            if let Some(icon) = &player.icon {
                card.painter.image(icon.id(),card.rect(x-16.0,y-16.0,32.0,32.0),egui::Rect::from_min_max(egui::Pos2::ZERO,egui::pos2(1.0,1.0)),Color32::WHITE);
            } else {
                card.fill(x-15.0,y-15.0,30.0,30.0,8.0,theme::BTN_HOVER);
                paint::note(&card,x,y,17.0,theme::WHITE);
            }
            let label = if c.text_w(name,10.5,W::Regular) <= w-2.0 { name }
                else if name=="Apple Music" { "Apple" }
                else { name.strip_suffix("音乐").unwrap_or(name) };
            card.text(x,118.0,label,10.5,W::Regular,paint::mix(theme::GRAY,theme::WHITE,hover),H::Center);
            if r.clicked() {
                cmds.push(Cmd::Open(player.target.clone()));
            }
        }
    }
}

#[cfg(test)]
impl Launcher {
    pub(crate) fn sample(count: usize) -> Self {
        let players = (0..count).map(|index| Player {
            index, target: PathBuf::from(PLAYERS[index]), icon: None,
        }).collect();
        Self { players, ..Default::default() }
    }

    #[cfg(windows)]
    pub(crate) fn installed(ctx: &egui::Context) -> Self {
        let players = discover(ctx);
        assert!(!players.is_empty());
        Self { players, ..Default::default() }
    }
}

#[test]
fn music_launcher_matches_only_player_ids_and_main_executables() {
    assert_eq!(player_index(r"{guid}\NetEase\CloudMusic\CloudMusic.EXE"),Some(0));
    assert_eq!(player_index("Tencent.QQMusic"),Some(1));
    assert_eq!(player_index("com.soda.music"),Some(2));
    assert_eq!(player_index("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"),Some(6));
    for id in [r"C:\CloudMusic\UnInstall.exe","QQMusicUpdater.exe","Spotify.exe.lnk","fake.kugou"] {
        assert_eq!(player_index(id),None);
    }
}
