use crate::error::{AppError, AppResult};
use serde_json::Value;
use std::fmt::Write;

pub(super) struct Email {
    pub subject: String,
    pub text: String,
    pub html: String,
}

// All substitutions are text nodes, never markup or attributes.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\n', "<br>")
}

fn sort_key<'a>(report: &'a Value, row: &'a Value, key: &str) -> (i64, &'a str) {
    match key {
        "name" | "group" => (
            0,
            report["sort_keys"][row[key].as_str().unwrap_or_default()]
                .as_str()
                .unwrap_or_default(),
        ),
        "dates" => (0, row[key][0].as_str().unwrap_or_default()),
        _ => (row[key].as_i64().unwrap_or_default(), ""),
    }
}

pub(super) fn render(cfg: &Value, report: &Value) -> AppResult<Email> {
    let expand = |key: &str| {
        cfg[key]
            .as_str()
            .unwrap_or_default()
            .replace("{开始日期}", report["start"].as_str().unwrap_or_default())
            .replace("{结束日期}", report["end"].as_str().unwrap_or_default())
            .replace("{周期周数}", &report["weeks"].to_string())
    };
    let subject = expand("title");
    if subject.trim().is_empty() || subject.contains(['\r', '\n']) {
        return Err(AppError::bad_request("标题不能为空，也不能包含换行"));
    }
    let opening = expand("opening");
    let closing = expand("closing");
    let mut text = format!("{subject}\n{opening}");
    let mut sections = String::new();
    for (kind, label) in [("late", "迟到"), ("absent", "旷班")] {
        let config = &cfg["sections"][kind];
        if config["enabled"] != true {
            continue;
        }
        let columns: Vec<_> = config["columns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|col| col["enabled"] == true)
            .filter_map(|col| {
                let key = col["key"].as_str()?;
                let title = match key {
                    "name" => "名称",
                    "count" => "次数",
                    "dates" => "日期时间",
                    "month_late" => "本月迟到(次)",
                    "group" => "分组",
                    _ => return None,
                };
                Some((key, title))
            })
            .collect();
        if columns.is_empty() {
            return Err(AppError::bad_request(format!("{label}至少需要启用一列")));
        }
        let mut rows: Vec<_> = report["sections"][kind]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        let people = rows.len();
        write!(text, "\n\n{label} · {people} 人\n").unwrap();
        write!(sections, r#"<h2 style="margin:24px 0 8px;color:#1B6D88;font-size:17px">{label} <span style="font-size:14px;font-weight:400">· {people} 人</span></h2>"#).unwrap();
        if rows.is_empty() {
            let empty = format!("本周期无{label}记录");
            text.push_str(&empty);
            write!(
                sections,
                r#"<div class="note" style="color:#4D616C;font-size:14px">{empty}</div>"#
            )
            .unwrap();
            continue;
        }
        let key = config["sort"]["key"].as_str().unwrap_or("count");
        rows.sort_by(|a, b| {
            let order = sort_key(report, a, key).cmp(&sort_key(report, b, key));
            let order = if config["sort"]["direction"] == "desc" {
                order.reverse()
            } else {
                order
            };
            order
                .then_with(|| sort_key(report, a, "name").cmp(&sort_key(report, b, "name")))
                .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
        });
        sections.push_str(r#"<table width="100%" cellspacing="0" style="border-spacing:0;border-radius:12px;overflow:hidden;text-align:left;font-size:14px;font-variant-numeric:tabular-nums"><thead><tr>"#);
        for (key, title) in &columns {
            let width = if *key == "dates" && columns.len() > 2 {
                "width:32%;"
            } else {
                ""
            };
            write!(sections, r#"<th scope="col" style="{width}padding:9px 8px;background:#EEF3F7;color:#4D616C;text-align:left;font-size:13px">{title}</th>"#).unwrap();
        }
        text.push_str(
            &columns
                .iter()
                .map(|(_, title)| *title)
                .collect::<Vec<_>>()
                .join("\t"),
        );
        sections.push_str("</tr></thead><tbody>");
        for row in rows {
            let mut cells = Vec::new();
            sections.push_str("<tr>");
            for &(key, _) in &columns {
                let value = match key {
                    "dates" => row[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    "name" | "group" => row[key].as_str().unwrap_or_default().to_owned(),
                    _ => row[key].to_string(),
                };
                write!(sections, r#"<td style="padding:10px 8px;vertical-align:top;border-bottom:1px solid #E3E9ED">{}</td>"#, escape(&value)).unwrap();
                cells.push(value.replace('\n', "、"));
            }
            sections.push_str("</tr>");
            text.push('\n');
            text.push_str(&cells.join("\t"));
        }
        sections.push_str("</tbody></table>");
    }
    let closing = if closing.is_empty() {
        String::new()
    } else {
        write!(text, "\n\n{closing}").unwrap();
        format!(
            r#"<p class="note" style="margin:24px 0 0;color:#4D616C;font-size:14px">{}</p>"#,
            escape(&closing)
        )
    };
    let title = escape(&subject);
    let heading = title.replacen(
        " · ",
        r#"<span class="separator"> · </span><span class="range">"#,
        1,
    );
    let heading = if heading != title {
        format!("{heading}</span>")
    } else {
        heading
    };
    let html = format!(
        include_str!("email.html"),
        title = title,
        heading = heading,
        opening = escape(&opening),
        sections = sections,
        closing = closing
    );
    Ok(Email {
        subject,
        text,
        html,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::push_reports::default_push_config;
    use serde_json::json;

    #[test]
    fn respects_visibility_and_escapes_html_only() {
        let mut cfg = default_push_config();
        cfg["sections"]["absent"]["enabled"] = json!(false);
        cfg["sections"]["late"]["columns"][4]["enabled"] = json!(false);
        cfg["opening"] = json!("第 {周期周数} 周\n<em>通知</em>");
        let mail = render(&cfg, &json!({"start":"2026-12-06", "end":"2026-12-12", "weeks":1,
            "sections":{"late":[{"name":"甲<&>","count":1,"dates":[],"month_late":3,"group":"隐藏组"}],
                        "absent":[{"name":"隐藏成员"}]}})).unwrap();
        assert_eq!(mail.subject, "考勤情况 · 2026-12-06 至 2026-12-12");
        assert!(mail.html.contains("甲&lt;&amp;&gt;"));
        assert!(mail.html.contains("第 1 周<br>&lt;em&gt;"));
        assert!(mail.text.contains("甲<&>"));
        for body in [&mail.text, &mail.html] {
            assert!(!body.contains("隐藏"));
        }
    }

    #[test]
    fn groups_shift_times_and_handles_empty_sections() {
        let mail = render(&default_push_config(), &json!({"start":"2026-12-06", "end":"2026-12-12", "weeks":1,
            "sections":{"late":[
                {"name":"陈嘉怡","count":1,"dates":["2026-12-10 09:00"],"month_late":1,"group":"外勤组"},
                {"name":"李明","count":2,"dates":["2026-12-07 09:00","2026-12-09 14:00"],"month_late":3,"group":"会员"}],
                "absent":[]}})).unwrap();
        assert!(mail.html.contains("09:00<br>2026-12-09"));
        for body in [&mail.text, &mail.html] {
            assert!(body.find("李明").unwrap() < body.find("陈嘉怡").unwrap());
            assert!(body.contains("本周期无旷班记录"));
        }
    }
}
