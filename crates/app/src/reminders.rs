// SPDX-License-Identifier: AGPL-3.0-only

//! Reminders of events and tasks: the system's notification when one goes off, and the panel that
//! keeps those not dismissed yet, as Thunderbird's reminder window does.

use beavermail_carddav::ical::Trigger;
use beavermail_core::Reminder;
use chrono::{DateTime, Local, TimeZone};
use eframe::egui::{self, Align, Layout, RichText, vec2};

use crate::icons::Icon;
use crate::theme::{self, Tokens};

/// What the panel was asked, by the reminder's place in the list.
pub enum Act {
    Open(usize),
    Snooze(usize, i64),
    Dismiss(usize),
    DismissAll,
}

/// The times a reminder can be put off by, in seconds, as Thunderbird offers them.
const SNOOZE: [(i64, &str); 7] = [(5 * 60, "5 minutes"), (10 * 60, "10 minutes"), (15 * 60, "15 minutes"), (30 * 60, "30 minutes"), (3600, "1 hour"), (2 * 3600, "2 hours"), (86_400, "1 day")];

/// The reminders offered for an event at a time: seconds from its start (before when negative).
pub const TIMED: [i64; 9] = [0, -5 * 60, -10 * 60, -15 * 60, -30 * 60, -3600, -2 * 3600, -86_400, -2 * 86_400];

/// The reminders offered for a day alone (an all-day event, a task due on a day): from its midnight here,
/// on the day at 9:00, the day before at 9:00, two days and a week before at 9:00.
pub const ALL_DAY: [i64; 4] = [9 * 3600, -15 * 3600, -(86_400 + 15 * 3600), -(6 * 86_400 + 15 * 3600)];

/// "1 hour 30 minutes", "2 days".
fn length(seconds: i64) -> String {
    let s = seconds.unsigned_abs();
    let parts: Vec<String> = [(s / 86_400, "day"), (s % 86_400 / 3600, "hour"), (s % 3600 / 60, "minute")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n} {unit}{}", if n == 1 { "" } else { "s" }))
        .collect();
    if parts.is_empty() { format!("{s} seconds") } else { parts.join(" ") }
}

/// A reminder as the user reads it: "15 minutes before", "The day before at 09:00", "1 hour before
/// due". `all_day` for an event or task on a day alone, `task` for one of a task.
pub fn label(trigger: &Trigger, all_day: bool, task: bool) -> String {
    let (seconds, from) = match trigger {
        Trigger::At(w) => return w.utc().map_or_else(|| "At a set time".to_owned(), |t| format!("At {}", t.with_timezone(&Local).format("%a %-d %b, %H:%M"))),
        Trigger::Start(s) => (*s, if task { "start" } else { "" }),
        Trigger::End(s) => (*s, if task { "due" } else { "the end" }),
    };
    if all_day {
        let (days, time) = (-seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
        let clock = format!("{:02}:{:02}", time / 3600, time % 3600 / 60);
        let day = match days {
            0 => "On the day".to_owned(),
            1 => "The day before".to_owned(),
            7 => "A week before".to_owned(),
            -1 => "The day after".to_owned(),
            d if d < 0 => format!("{} days after", -d),
            d => format!("{d} days before"),
        };
        return format!("{day} at {clock}");
    }
    let from = if from.is_empty() { String::new() } else { format!(" {from}") };
    match seconds {
        0 if from.is_empty() => "At the start".to_owned(),
        0 => format!("At{from}").replace("At due", "When due"),
        s if s < 0 => format!("{} before{from}", length(s)),
        s => format!("{} after{}", length(s), if from.is_empty() { " the start".to_owned() } else { from }),
    }
}

/// The reminders as chips side by side, wrapped (inside a vertical ui, so a form's grid row grows
/// with the lines), one click removing one, and Add reminder with the `offered` ones not set yet: the reminders from
/// then on when changed.
pub fn chips(ui: &mut egui::Ui, t: &Tokens, id: &str, current: &[Trigger], offered: &[Trigger], all_day: bool, task: bool) -> Option<Vec<Trigger>> {
    let mut changed = None;
    let chip = |icon: Icon, text: &str| egui::Button::image_and_text(icon.image(14.0, t.text_dim), RichText::new(text).size(13.0)).corner_radius(egui::CornerRadius::same(14)).min_size(vec2(0.0, 28.0));
    ui.vertical(|ui| ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        for (at, trigger) in current.iter().enumerate() {
            let text = label(trigger, all_day, task);
            if ui.add(chip(Icon::X, &text)).on_hover_text(format!("Remove \"{text}\"")).clicked() {
                let mut rest = current.to_vec();
                rest.remove(at);
                changed = Some(rest);
            }
        }
        let left: Vec<&Trigger> = offered.iter().filter(|o| !current.contains(o)).collect();
        if left.is_empty() {
            return;
        }
        let look = egui::containers::menu::MenuConfig::new().style(crate::views::menu_look);
        egui::containers::menu::MenuButton::from_button(chip(Icon::Plus, "Add reminder")).config(look).ui(ui, |ui| {
            ui.push_id(id, |ui| {
                for trigger in left {
                    if ui.button(label(trigger, all_day, task)).clicked() {
                        let mut all = current.to_vec();
                        all.push(trigger.clone());
                        changed = Some(all);
                        ui.close();
                    }
                }
            });
        });
    }));
    changed
}

/// The panel's width, and how far it sits above the window's bottom edge: clear of the status bar.
const WIDTH: f32 = 380.0;
const LIFT: f32 = theme::CONTROL_H + 26.0;

fn local(at: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(at, 0).single()
}

/// "today", "tomorrow", "yesterday" or "Mon 12 Oct", for the day of `at` seen from `now`.
fn day(at: DateTime<Local>, now: DateTime<Local>) -> String {
    match (at.date_naive() - now.date_naive()).num_days() {
        0 => "today".into(),
        1 => "tomorrow".into(),
        -1 => "yesterday".into(),
        _ => at.format("%a %-d %b").to_string(),
    }
}

/// "5 minutes", "1 hour", "3 days".
fn span(seconds: i64) -> String {
    let (n, unit) = match seconds.abs() {
        s if s < 3600 => ((s + 59) / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// When the event or task is, from now: "In 15 minutes, 09:00", "Started 5 minutes ago, 09:00",
/// "Tomorrow, all day", "Due today at 18:00", "Overdue, due Mon 12 Oct".
pub fn when(r: &Reminder, now: i64) -> String {
    let (Some(at), Some(here)) = (local(r.start), local(now)) else { return String::new() };
    let day = day(at, here);
    let capital = |s: String| s[..1].to_uppercase() + &s[1..];
    let clock = at.format("%H:%M");
    match (r.task, r.all_day) {
        (true, true) if at.date_naive() < here.date_naive() => format!("Overdue, due {day}"),
        (true, true) => capital(format!("due {day}")),
        (true, false) if r.start < now => format!("Overdue, due {day} at {clock}"),
        (true, false) => capital(format!("due {day} at {clock}")),
        (false, true) => format!("{}, all day", capital(day)),
        (false, false) if r.start - now > 12 * 3600 => format!("{}, {clock}", capital(day)),
        (false, false) if r.start > now => format!("In {}, {clock}", span(r.start - now)),
        (false, false) if now - r.start < 60 => format!("Now, {clock}"),
        (false, false) => format!("Started {} ago, {clock}", span(now - r.start)),
    }
}

/// Shows `r` as the system's notification, off the window's thread, and calls `open` when it is
/// clicked. On macOS it is sent only once waited on, so it is always waited on.
pub fn notify(r: &Reminder, now: i64, open: impl FnOnce() + Send + 'static) {
    let (title, body) = (r.title.clone(), when(r, now));
    std::thread::spawn(move || {
        use notify_rust::NotificationResponse as Response;
        let mut n = notify_rust::Notification::new();
        n.appname("BeaverMail").summary(&title).body(&body).icon("beavermail").action("default", "Open").timeout(notify_rust::Timeout::Never);
        let shown = n.show().and_then(|handle| {
            handle.wait_for_response(|response: &Response| {
                if matches!(response, Response::Default) || matches!(response, Response::Action(a) if a == "default") {
                    open();
                }
            })
        });
        if let Err(e) = shown {
            log::warn!("reminder: the system's notification failed: {e}");
        }
    });
}

/// The reminders gone off and not put off, in a panel at the bottom right, above the status bar.
pub fn panel(ctx: &egui::Context, t: &Tokens, reminders: &[Reminder], now: i64) -> Option<Act> {
    let shown: Vec<usize> = (0..reminders.len()).filter(|&i| reminders[i].snoozed.is_none_or(|s| s <= now)).collect();
    if shown.is_empty() {
        return None;
    }
    ctx.request_repaint_after(std::time::Duration::from_secs(60 - (now % 60).unsigned_abs())); // "In 9 minutes" moves on
    let mut act = None;
    egui::Area::new(egui::Id::new("reminders")).order(egui::Order::Foreground).anchor(egui::Align2::RIGHT_BOTTOM, vec2(-16.0, -LIFT)).show(ctx, |ui| {
        egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
            ui.set_width(WIDTH);
            ui.allocate_ui_with_layout(vec2(WIDTH, theme::CONTROL_H), Layout::left_to_right(Align::Center), |ui| {
                ui.add(Icon::Bell.image(crate::icons::SIZE, t.accent));
                let title = if shown.len() == 1 { "Reminder".to_owned() } else { format!("{} reminders", shown.len()) };
                ui.label(RichText::new(title).size(theme::SUBTITLE).family(theme::bold()).color(t.text));
                if shown.len() > 1 {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Dismiss all").clicked() {
                            act = Some(Act::DismissAll);
                        }
                    });
                }
            });
            let room = (ctx.content_rect().height() * 0.6).max(200.0);
            egui::ScrollArea::vertical().max_height(room).min_scrolled_height(room).auto_shrink([false, true]).show(ui, |ui| {
                // Room for the scroll bar right of the buttons.
                ui.set_max_width(WIDTH - 14.0);
                for (n, &i) in shown.iter().enumerate() {
                    if n > 0 {
                        ui.separator();
                    }
                    if let Some(a) = row(ui, t, &reminders[i], i, now) {
                        act = Some(a);
                    }
                }
            });
        });
    });
    act
}

fn row(ui: &mut egui::Ui, t: &Tokens, r: &Reminder, i: usize, now: i64) -> Option<Act> {
    let mut act = None;
    ui.add_space(4.0);
    // Title and time as tall as their text, not as a control.
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 0.0;
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.horizontal(|ui| {
            ui.add(if r.task { Icon::ListChecks } else { Icon::Calendar }.image(crate::icons::SIZE, t.text_dim));
            let title = if r.title.trim().is_empty() { "(no title)" } else { r.title.as_str() };
            let what = if r.task { "Open the task" } else { "Open the event" };
            let link = ui.add(egui::Label::new(RichText::new(title).family(theme::bold()).color(t.text)).truncate().sense(egui::Sense::click()));
            if link.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(what).clicked() {
                act = Some(Act::Open(i));
            }
        });
        ui.horizontal(|ui| {
            ui.add_space(crate::icons::SIZE + ui.spacing().item_spacing.x);
            ui.label(RichText::new(when(r, now)).size(13.0).color(t.text_dim));
        });
    });
    ui.add_space(4.0);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), theme::CONTROL_H), Layout::right_to_left(Align::Center), |ui| {
        if crate::views::primary_button(ui, t, "Dismiss", true).clicked() {
            act = Some(Act::Dismiss(i));
        }
        ui.menu_button("Snooze", |ui| {
            for (seconds, label) in SNOOZE {
                if ui.button(format!("For {label}")).clicked() {
                    act = Some(Act::Snooze(i, seconds));
                }
            }
        });
        if ui.button("Open").clicked() {
            act = Some(Act::Open(i));
        }
    });
    act
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(d: u32, h: u32, m: u32) -> i64 {
        Local.with_ymd_and_hms(2026, 10, d, h, m, 0).unwrap().timestamp()
    }

    fn reminder(task: bool, all_day: bool, start: i64) -> Reminder {
        Reminder { uid: "u".into(), task, title: "Standup".into(), start, all_day, at: start, snoozed: None }
    }

    #[test]
    fn a_reminder_is_named_as_read() {
        assert_eq!(label(&Trigger::Start(0), false, false), "At the start");
        assert_eq!(label(&Trigger::Start(-900), false, false), "15 minutes before");
        assert_eq!(label(&Trigger::Start(-5400), false, false), "1 hour 30 minutes before");
        assert_eq!(label(&Trigger::End(-300), false, false), "5 minutes before the end");
        assert_eq!(label(&Trigger::Start(600), false, false), "10 minutes after the start");
        assert_eq!(label(&Trigger::End(0), false, true), "When due");
        assert_eq!(label(&Trigger::End(-3600), false, true), "1 hour before due");
        let named: Vec<String> = ALL_DAY.iter().map(|s| label(&Trigger::Start(*s), true, false)).collect();
        assert_eq!(named, ["On the day at 09:00", "The day before at 09:00", "2 days before at 09:00", "A week before at 09:00"]);
    }

    #[test]
    fn when_says_how_far_off_it_is() {
        let now = at(12, 8, 45);
        assert_eq!(when(&reminder(false, false, at(12, 9, 0)), now), "In 15 minutes, 09:00");
        assert_eq!(when(&reminder(false, false, at(12, 8, 45)), now), "Now, 08:45");
        assert_eq!(when(&reminder(false, false, at(12, 8, 40)), now), "Started 5 minutes ago, 08:40");
        assert_eq!(when(&reminder(false, false, at(13, 9, 0)), now), "Tomorrow, 09:00");
        assert_eq!(when(&reminder(false, true, at(13, 0, 0)), now), "Tomorrow, all day");
        assert_eq!(when(&reminder(true, false, at(12, 18, 0)), now), "Due today at 18:00");
        assert_eq!(when(&reminder(true, false, at(12, 8, 0)), now), "Overdue, due today at 08:00");
        assert_eq!(when(&reminder(true, true, at(10, 0, 0)), now), "Overdue, due Sat 10 Oct");
    }
}
