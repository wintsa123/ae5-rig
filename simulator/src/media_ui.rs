use crate::media::{self, Action, BatterySetting, BATTERY_VOLTAGES};
use gtk::{glib, prelude::*};
use std::{path::PathBuf, sync::mpsc, thread, time::Duration};

enum Request {
    Media(Action),
    Battery(Option<BatterySetting>),
}

enum Reply {
    Media(String),
    Battery(BatterySetting),
}

pub fn show(window: &gtk::Window, link: PathBuf) {
    let dialog = gtk::Dialog::with_buttons(
        Some("ZeehoMB 离线推送"), Some(window), gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[("关闭", gtk::ResponseType::Close)],
    );
    dialog.set_modal(true);
    dialog.set_default_size(520, -1);
    let body = super::card();
    body.set_border_width(12);
    dialog.content_area().add(&body);
    let status = super::label("等待发送 · 回执来自当前仪表固件", "rig-readout");
    status.set_line_wrap(true);
    let (send, receive) = mpsc::channel();
    let (probe_send, probe_receive) = mpsc::channel();
    let probe_link = link.clone();
    thread::spawn(move || {
        if let Ok(setting) = media::battery(&probe_link, None) {
            let _ = probe_send.send(setting);
        }
    });
    let request = {
        let (controls, status) = (body.clone(), status.clone());
        move |request| {
            controls.set_sensitive(false);
            status.set_text("等待仪表回执…");
            let (link, send) = (link.clone(), send.clone());
            thread::spawn(move || {
                let result = match request {
                    Request::Media(action) => action.run(&link).map(Reply::Media),
                    Request::Battery(setting) => media::battery(&link, setting).map(Reply::Battery),
                };
                let _ = send.send(result);
            });
        }
    };
    let operation = {
        let request = request.clone();
        move |action| request(Request::Media(action))
    };

    let speed = row(&body, "车速表显");
    for (title, value) in [("读取", None), ("显示实际轮速", Some(true)), ("恢复原厂表显", Some(false))] {
        let operation = operation.clone();
        button(&speed, title, move || operation(Action::Speed(value)));
    }

    let cards = row(&body, "速度卡");
    let opacity = gtk::SpinButton::with_range(0.0, 100.0, 1.0);
    opacity.set_value(100.0);
    cards.pack_start(&opacity, false, false, 0);
    let set_opacity = operation.clone();
    button(&cards, "设置不透明度 %", move || set_opacity(Action::CardOpacity(opacity.value_as_int() as u8)));
    let card_status = operation.clone();
    button(&cards, "读取", move || card_status(Action::CardRead));
    for (title, count) in [("单卡", 1), ("双卡", 2)] {
        let operation = operation.clone();
        button(&cards, title, move || operation(Action::CardCount(count)));
    }

    let wallpapers = row(&body, "壁纸编号");
    let wallpaper_slot = gtk::SpinButton::with_range(1.0, 10.0, 1.0);
    wallpaper_slot.set_value(1.0);
    wallpapers.pack_start(&wallpaper_slot, false, false, 0);
    let wallpaper = operation.clone();
    let wallpaper_dialog = dialog.downgrade();
    button(&wallpapers, "选文件并推送", move || {
        if let Some(dialog) = wallpaper_dialog.upgrade() {
            if let Some(path) = choose(dialog.upcast_ref(), "壁纸 ZIP", &["*.zip", "*.ZIP"]) {
                wallpaper(Action::Wallpaper(wallpaper_slot.value_as_int() as u8, path));
            }
        }
    });

    let audio = row(&body, "动作音效 MP3");
    let audio_slot = gtk::SpinButton::with_range(1.0, 5.0, 1.0);
    audio_slot.set_value(1.0);
    audio.pack_start(&audio_slot, false, false, 0);
    let audio_status = operation.clone();
    button(&audio, "读取支持状态", move || audio_status(Action::AudioRead));
    let audio_dialog = dialog.downgrade();
    button(&audio, "选文件并推送", move || {
        if let Some(dialog) = audio_dialog.upgrade() {
            if let Some(path) = choose(dialog.upcast_ref(), "动作音效 MP3", &["*.mp3", "*.MP3"]) {
                operation(Action::Audio(audio_slot.value_as_int() as u8, path));
            }
        }
    });

    let battery = gtk::Box::new(gtk::Orientation::Vertical, 7);
    battery.set_no_show_all(true);
    body.pack_start(&battery, false, false, 0);
    let battery_title = row(&battery, "自定义电池续航");
    let current = super::label("", "rig-readout");
    battery_title.pack_start(&current, false, false, 0);
    let fields = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    battery.pack_start(&fields, false, false, 0);
    let voltage = gtk::ComboBoxText::new();
    voltage.append(Some("unset"), "选择标称电压");
    for volts in BATTERY_VOLTAGES {
        voltage.append(Some(&volts.to_string()), &format!("{volts} V"));
    }
    fields.pack_start(&voltage, false, false, 0);
    let capacity = gtk::Entry::new();
    capacity.set_placeholder_text(Some("容量 1–999 Ah"));
    capacity.set_width_chars(12);
    capacity.set_input_purpose(gtk::InputPurpose::Digits);
    fields.pack_start(&capacity, false, false, 0);
    let read = request.clone();
    button(&fields, "读取", move || read(Request::Battery(None)));
    let save = request.clone();
    let (save_voltage, save_capacity, save_status) = (voltage.clone(), capacity.clone(), status.clone());
    button(&fields, "保存", move || {
        let volts = save_voltage.active_id().and_then(|id| id.parse().ok());
        let ah = save_capacity.text().trim().parse::<u16>().ok().filter(|ah| (1..=999).contains(ah));
        if let (Some(volts), Some(ah)) = (volts, ah) {
            save(Request::Battery(Some(BatterySetting::Custom { volts, ah })));
        } else {
            save_status.set_text("请选择标称电压并填写 1–999 Ah 的整数容量");
        }
    });
    button(&fields, "恢复默认", move || request(Request::Battery(Some(BatterySetting::Factory))));
    let refresh_battery = move |setting| {
        match setting {
            BatterySetting::Factory => {
                current.set_text("当前使用原厂续航数据");
                voltage.set_active_id(Some("unset"));
                capacity.set_text("");
            }
            BatterySetting::Custom { volts, ah } => {
                current.set_text(&format!("当前设置 {volts} V / {ah} Ah"));
                voltage.set_active_id(Some(&volts.to_string()));
                capacity.set_text(&ah.to_string());
            }
        }
    };

    dialog.content_area().pack_start(&status, false, false, 12);
    let timer = glib::timeout_add_local(Duration::from_millis(70), move || {
        if let Ok(setting) = probe_receive.try_recv() {
            refresh_battery(setting);
            battery.set_no_show_all(false);
            battery.show_all();
        }
        if let Ok(result) = receive.try_recv() {
            match result {
                Ok(Reply::Media(message)) => status.set_text(&message),
                Ok(Reply::Battery(setting)) => {
                    refresh_battery(setting);
                    status.set_text("仪表已确认当前电池设置");
                }
                Err(error) => status.set_text(&format!("请求失败 · {error:#}")),
            }
            body.set_sensitive(true);
        }
        glib::ControlFlow::Continue
    });
    dialog.show_all();
    dialog.run();
    timer.remove();
    dialog.close();
}

fn row(body: &gtk::Box, title: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 7);
    let label = super::label(title, "rig-field");
    label.set_size_request(105, -1);
    row.pack_start(&label, false, false, 0);
    body.pack_start(&row, false, false, 0);
    row
}

fn button(row: &gtk::Box, text: &str, click: impl Fn() + 'static) {
    let button = gtk::Button::with_label(text);
    button.connect_clicked(move |_| click());
    row.pack_start(&button, false, false, 0);
}

fn choose(parent: &gtk::Window, kind: &str, patterns: &[&str]) -> Option<PathBuf> {
    let picker = gtk::FileChooserNative::new(Some(kind), Some(parent), gtk::FileChooserAction::Open, Some("发送"), Some("取消"));
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(kind));
    for pattern in patterns {
        filter.add_pattern(pattern);
    }
    picker.add_filter(filter);
    if picker.run() == gtk::ResponseType::Accept { picker.filename() } else { None }
}
