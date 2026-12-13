// ext-password 内容脚本（M5.2）：登录表单检测 + 提交捕获。
//
// 与主进程只有一条通道：document.title 上的 `RBPW:` 前缀（CEF 158 的
// --load-extension 下 content script 是唯一活的扩展上下文——M4.4 实测
// service worker 不会启动；主进程在 on_title_change 里拦截前缀，不把
// 它显示成标签标题）。
//
// 填充方向不经过这里：主进程直接 execute_java_script 写入值（见
// app::passwords::fill_into），本脚本只负责「捕获」。
//
// 红线：origin 由主进程从页面真实 URL 反查，脚本不上报 origin。
(function () {
  "use strict";

  // 用户名候选：常见 name/id 关键词 + type=email + 可见 type=text。
  // 复杂 SPA 场景不追求全覆盖，M5 的承诺是「标准登录表单」。
  function findUsernameField(form, passwordField) {
    const scope = form || document;
    const candidates = scope.querySelectorAll(
      'input[type=email], input[name*=user i], input[name*=email i], ' +
      'input[name*=login i], input[id*=user i], input[id*=email i], ' +
      'input[id*=login i]'
    );
    for (const el of candidates) {
      if (el.type === 'password' || el.type === 'hidden' || el.disabled) continue;
      return el;
    }
    // 兜底：password 字段前面最近的可见文本框。
    if (passwordField) {
      let sib = passwordField;
      for (let i = 0; i < 4 && sib; i++) {
        sib = sib.previousElementSibling;
        if (
          sib &&
          sib.tagName === 'INPUT' &&
          (sib.type === 'text' || sib.type === 'email')
        ) {
          return sib;
        }
      }
    }
    return null;
  }

  function b64url(s) {
    // encodeURIComponent → utf-8 字节 → base64，再转 url-safe 去 padding。
    const bytes = new TextEncoder().encode(s);
    let bin = '';
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  }

  function report(username, password) {
    if (!password) return;
    const payload = 'u=' + b64url(username || '') + ';p=' + b64url(password);
    document.title = 'RBPW:' + payload;
  }

  // 诊断：脚本注入即上报（e2e 用它确认 content script 真的活着）。
  // 写在 load 事件前后都可能没 DOM，直接 document.readyState 分支。
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => {
      document.title = 'RBEXT:pw.cs=loaded';
    });
  } else {
    document.title = 'RBEXT:pw.cs=loaded';
  }

  let lastReported = '';
  function capture(form) {
    const p = form ? form.querySelector('input[type=password]') : null;
    const pw = p || document.querySelector('input[type=password]');
    if (!pw || !pw.value) return;
    const u = findUsernameField(form, pw);
    const username = u ? u.value : '';
    const key = username + '\n' + pw.value;
    if (key === lastReported) return; // 同一凭据不重复上报
    lastReported = key;
    report(username, pw.value);
  }

  // submit 捕获（含 JS 调 requestSubmit 的场景）；SPA 用 fetch 登录的
  // 不在 M5 范围内。
  window.addEventListener(
    'submit',
    (e) => {
      try {
        capture(e.target && e.target.tagName === 'FORM' ? e.target : null);
      } catch (_) {}
    },
    true
  );

  // 兜底：password 字段上按回车（有些站点没有 <form>）。
  document.addEventListener(
    'keydown',
    (e) => {
      if (e.key !== 'Enter') return;
      const t = e.target;
      if (t && t.tagName === 'INPUT' && t.type === 'password' && t.value) {
        capture(null);
      }
    },
    true
  );
})();
