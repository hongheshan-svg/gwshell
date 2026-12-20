//! The few pages a person sees in the browser. All text from outside goes
//! through `escape_html`. No script, no style, no external resource.

use crate::util::escape_html;

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title></head><body>{}</body></html>",
        escape_html(title),
        body
    )
}

/// A short fingerprint of an endpoint id, in groups, to compare by eye.
pub fn fingerprint(endpoint: &str) -> String {
    endpoint
        .as_bytes()
        .chunks(4)
        .take(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn confirm(login: &str, token: &str, name: &str, endpoint: &str) -> String {
    page(
        "登录 GWShell / GWShell sign-in",
        &format!(
            "<h1>登录 GWShell？</h1>\
<p>有一台电脑要用你的微信登录：<br>A computer asks to be signed in with your WeChat:</p>\
<p><b>{}</b><br>ID {}</p>\
<p>只有你刚刚在自己的电脑上点了登录，才点“是”。否则可能是别人想把他的电脑连到你的账号。</p>\
<p>Continue only if you started this just now on a computer that you use. \
Otherwise somebody else may be trying to link their computer to your account.</p>\
<form method=\"post\" action=\"/v1/login/confirm\">\
<input type=\"hidden\" name=\"id\" value=\"{}\"><input type=\"hidden\" name=\"token\" value=\"{}\">\
<button name=\"decision\" value=\"yes\">是，登录这台电脑 / Yes</button> \
<button name=\"decision\" value=\"no\">否，取消 / No</button></form>",
            escape_html(name),
            escape_html(&fingerprint(endpoint)),
            escape_html(login),
            escape_html(token)
        ),
    )
}

pub fn message(title: &str, text: &str) -> String {
    page(
        title,
        &format!(
            "<h1>{}</h1><p>{}</p>",
            escape_html(title),
            escape_html(text)
        ),
    )
}
