use super::*;
use crate::player::controller::Sleep;
use rusqlite::{Connection, params};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct Note {
    id: i64,
    video: String,
    title: String,
    time: f64,
    body: String,
}

impl Note {
    fn stamp(&self) -> String {
        let n = self.time as u64;
        format!("{:02}:{:02}", n / 60, n % 60)
    }

    fn markdown(&self) -> String {
        let id: String = url::form_urlencoded::byte_serialize(self.video.as_bytes()).collect();
        format!(
            "- [{}](https://www.youtube.com/watch?v={id}&t={}s) — {}\n",
            self.stamp(),
            self.time as u64,
            self.body.replace('\n', " ")
        )
    }
}

fn save(c: &Connection, video: &VideoItem, time: f64, text: &str) -> rusqlite::Result<usize> {
    c.execute("INSERT INTO video_notes(video_id,video_title,channel_name,timestamp_secs,note,created_at) VALUES(?,?,?,?,?,unixepoch())",
        params![video.id, video.title, video.channel_name, time, text])
}

fn read(c: &Connection, video: Option<&str>) -> rusqlite::Result<Vec<Note>> {
    let mut statement = c.prepare("SELECT id,video_id,video_title,timestamp_secs,note FROM video_notes WHERE ?1 IS NULL OR video_id=?1 ORDER BY video_id,timestamp_secs,id")?;
    statement
        .query_map([video], |r| {
            Ok(Note {
                id: r.get(0)?,
                video: r.get(1)?,
                title: r.get(2)?,
                time: r.get(3)?,
                body: r.get(4)?,
            })
        })?
        .collect()
}

pub fn capture(window: &mut Window, cx: &mut App) {
    if crate::incognito::active() {
        toast(cx, t("Incognito"));
        return;
    }
    let pl = player(cx);
    let Some(video) = pl.read(cx).video.clone() else {
        return;
    };
    let time = pl.read(cx).time;
    prompt_text("Notes", "Notes", window, cx, move |text, _, cx| {
        if crate::incognito::active() {
            return;
        }
        let result = save(&store::db().lock(), &video, time, &text);
        toast(
            cx,
            if result.is_ok() {
                t("Saved")
            } else {
                t("Error")
            },
        );
    });
}

pub fn notes(window: &mut Window, cx: &mut App) {
    if let Some(app) = cx.global::<AppHandle>().0.upgrade() {
        app.update(cx, |a, cx| a.open_palette(true, window, cx));
    }
}

#[derive(Clone)]
pub struct Command(String, Arc<dyn Fn(&mut Window, &mut App)>);
impl Command {
    pub(super) fn accepts(&self, query: &str) -> bool {
        matches(&self.0, query)
    }
}

fn command(name: impl Into<String>, action: impl Fn(&mut Window, &mut App) + 'static) -> Command {
    Command(name.into(), Arc::new(action))
}
fn matches(label: &str, query: &str) -> bool {
    let label = label.to_lowercase();
    query
        .split_whitespace()
        .all(|word| label.contains(&word.to_lowercase()))
}

impl AppView {
    pub(super) fn open_palette(
        &mut self,
        local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut items = Vec::new();
        let video = player(cx).read(cx).video.clone();
        if local && video.is_none() {
            return;
        }
        if !crate::incognito::active() {
            if video.is_some() {
                items.push(command(format!("{}   +   N", t("Notes")), capture));
            }
            if let Ok(rows) = read(
                &store::db().lock(),
                if local {
                    video.as_ref().map(|v| v.id.as_str())
                } else {
                    None
                },
            ) {
                if local && !rows.is_empty() {
                    let md = rows.iter().map(Note::markdown).collect::<String>();
                    items.push(command(
                        format!("{} · Markdown", t("Copy")),
                        move |_, cx| copy_text_to_clipboard(md.clone(), cx),
                    ));
                }
                for n in rows {
                    let name = format!("{}  {}  ·  {}", n.stamp(), n.body, n.title);
                    let id = n.id;
                    items.push(command(name.clone(), move |window, cx| {
                        let pl = player(cx);
                        if pl.read(cx).video.as_ref().is_some_and(|v| v.id == n.video) {
                            pl.update(cx, |p, _| p.seek_to(n.time));
                        } else {
                            navigate(
                                Route::Watch {
                                    id: n.video.clone(),
                                    playlist: None,
                                    start: Some(n.time),
                                },
                                window,
                                cx,
                            );
                        }
                    }));
                    if local {
                        items.push(command(
                            format!("{} · {}", t("Edit"), name),
                            move |window, cx| {
                                prompt_text("Edit", "Notes", window, cx, move |text, _, cx| {
                                    if store::db()
                                        .lock()
                                        .execute(
                                            "UPDATE video_notes SET note=? WHERE id=?",
                                            params![text, id],
                                        )
                                        .is_err()
                                    {
                                        toast(cx, t("Error"))
                                    }
                                });
                                if let Some(app) = cx.global::<AppHandle>().0.upgrade() {
                                    app.read(cx).dialog_input.clone().update(cx, |i, cx| {
                                        i.set_value(n.body.clone(), window, cx)
                                    });
                                }
                            },
                        ));
                        items.push(command(
                            format!("{} · {}", t("Delete"), name),
                            move |window, cx| {
                                confirm("Delete", "Notes", "Delete", window, cx, move |_, cx| {
                                    if store::db()
                                        .lock()
                                        .execute("DELETE FROM video_notes WHERE id=?", [id])
                                        .is_err()
                                    {
                                        toast(cx, t("Error"))
                                    }
                                });
                            },
                        ));
                    }
                }
            }
        }
        if !local {
            let mut quick = vec![
                command(t("Focus mode"), |window, cx| {
                    let watch = cx
                        .global::<AppHandle>()
                        .0
                        .upgrade()
                        .is_some_and(|app| matches!(app.read(cx).route, Route::Watch { .. }));
                    if watch {
                        toggle_windowed_fullscreen(window, cx);
                    }
                }),
                command("PiP", |_, cx| {
                    if let Some(h) = pip::handle(cx) {
                        let _ = h.update(cx, |_, w, cx| pip::close(w, cx));
                    } else {
                        pip::open(cx)
                    }
                }),
                command(t("Incognito"), |_, cx| {
                    set_incognito(!crate::incognito::active(), cx)
                }),
                command(t("Audio only"), |_, cx| {
                    player(cx).update(cx, |p, cx| p.set_audio_only(!p.audio_only, cx))
                }),
                command(
                    format!(
                        "{} · {}",
                        t("Gaming mode"),
                        t(if store::settings_snapshot().gaming_mode {
                            "On"
                        } else {
                            "Off"
                        })
                    ),
                    |_, cx| crate::ui::app::toggle_gaming_mode(cx),
                ),
                command(format!("{} (Ctrl+Shift+M)", t("Boss / Panic mute")), |w, cx| {
                    crate::ui::app::trigger_boss_mute(w, cx)
                }),
                command(t("Night audio"), |_, cx| {
                    store::update_settings(|s| s.night_audio ^= true);
                    crate::player::controller::apply_settings(cx);
                }),
                command(t("Clear image cache"), |_, cx| image_cache::clear(cx)),
                command(t("Theme"), |w, cx| {
                    store::update_settings(|s| {
                        s.theme = if s.theme == "light" { "dark" } else { "light" }.into()
                    });
                    apply_theme(Some(w), cx);
                    cx.refresh_windows();
                }),
            ];
            for minutes in [0u64, 15, 30, 45, 60, 1] {
                let label = match minutes {
                    0 => t("Off").to_string(),
                    1 => t("End of current video").to_string(),
                    m => format!("{m} min"),
                };
                quick.push(command(
                    format!("{} · {label}", t("Sleep timer")),
                    move |_, cx| {
                        player(cx).update(cx, |p, cx| {
                            p.sleep = match minutes {
                                0 => Sleep::Off,
                                1 => Sleep::End,
                                m => Sleep::Until(Instant::now() + Duration::from_secs(m * 60)),
                            };
                            cx.notify();
                        })
                    },
                ));
            }
            let sidebar_data = self.sidebar_data();
            for (i, tab) in self.tabs.iter().enumerate() {
                let route = if i == self.active_tab {
                    &self.route
                } else {
                    &tab.route
                };
                let app = cx.entity().downgrade();
                quick.push(command(
                    format!(
                        "{} · {}",
                        i + 1,
                        Self::tab_label(route, tab.player.as_ref(), &sidebar_data.subs, cx)
                    ),
                    move |w, cx| {
                        let _ = app.update(cx, |a, cx| a.switch_tab(i, w, cx));
                    },
                ));
            }
            for section in settings::section_names() {
                let app = cx.entity().downgrade();
                quick.push(command(
                    format!("{} · {}", t("Settings"), t(section)),
                    move |w, cx| {
                        let _ = app.update(cx, |a, cx| {
                            a.go(Route::Settings, w, cx);
                            if let Ok(page) = a.page.clone().downcast::<settings::SettingsPage>() {
                                page.update(cx, |page, cx| page.find(t(section).into(), w, cx));
                            }
                        });
                    },
                ));
            }
            for pl in store::playlists() {
                quick.push(command(
                    format!("{} · {}", t("Playlist"), pl.name),
                    move |w, cx| navigate(Route::LocalPlaylist(pl.id), w, cx),
                ));
            }
            quick.extend(items);
            items = quick;
        }
        self.dialog_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(
                t(if local { "Notes" } else { "Search" }).to_owned(),
                window,
                cx,
            );
        });
        self.command_index = 0;
        self.command_scroll = ScrollHandle::new();
        self.dialog = Some(Dialog::Palette(items));
        window.focus(&self.dialog_input.read(cx).focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn run_command(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Palette(items)) = &self.dialog else {
            return;
        };
        let query = self.dialog_input.read(cx).value().to_string();
        let action = items
            .iter()
            .filter(|c| matches(&c.0, &query))
            .nth(index)
            .cloned();
        self.dialog = None;
        window.focus(&self.focus, cx);
        if let Some(command) = action {
            window.defer(cx, move |w, cx| (command.1)(w, cx));
        } else {
            self.go(Route::Settings, window, cx);
            if let Ok(page) = self.page.clone().downcast::<settings::SettingsPage>() {
                page.update(cx, |page, cx| page.find(query, window, cx));
            }
        }
        cx.notify();
    }

    pub(super) fn palette_body(&self, items: &[Command], cx: &mut Context<Self>) -> AnyElement {
        let query = self.dialog_input.read(cx).value();
        let p = pal(cx);
        let mut list = div()
            .id("commands")
            .max_h(px(240.))
            .overflow_y_scroll()
            .track_scroll(&self.command_scroll);
        for (i, item) in items.iter().filter(|c| matches(&c.0, &query)).enumerate() {
            list = list.child(
                div()
                    .id(("command", i))
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .truncate()
                    .cursor_pointer()
                    .when(i == self.command_index, |d| d.bg(p.surface2))
                    .hover(move |s| s.bg(p.hover))
                    .child(item.0.clone())
                    .on_click(cx.listener(move |this, _, w, cx| this.run_command(i, w, cx))),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Input::new(&self.dialog_input))
            .child(list)
            .child(
                pill("cmd-settings", Some("settings"), "Search settings", cx)
                    .on_click(cx.listener(|this, _, w, cx| this.run_command(usize::MAX, w, cx))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Connection, Sleep, VideoItem, matches, read, save, store};
    #[test]
    fn search_tokens() {
        assert!(matches("Night audio", "AU night"));
        assert!(!matches("Night audio", "night timer"));
    }
    #[test]
    fn timer_end() {
        assert!(Sleep::End.due(true));
        assert!(!Sleep::End.due(false));
        assert!(!Sleep::Off.due(true));
    }
    #[test]
    fn notes_round_trip() {
        let c = Connection::open_in_memory().unwrap();
        for _ in 0..2 {
            c.execute_batch(store::TABLES).unwrap();
        }
        let v = VideoItem {
            id: "abc".into(),
            ..Default::default()
        };
        save(&c, &v, 262.25, "demo").unwrap();
        let n = read(&c, Some("abc")).unwrap().remove(0);
        assert!(
            n.markdown()
                .contains("[04:22](https://www.youtube.com/watch?v=abc&t=262s)")
        );
        c.execute("UPDATE video_notes SET note='edit' WHERE id=?", [n.id])
            .unwrap();
        assert_eq!(read(&c, None).unwrap()[0].body, "edit");
        c.execute("DELETE FROM video_notes WHERE id=?", [n.id])
            .unwrap();
        assert!(read(&c, None).unwrap().is_empty());
    }
}
