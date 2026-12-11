(request) => {
  const snapshotKey = Symbol.for("aiclaw.browser.controls");
  const controls = 'a[href], button, input:not([type=hidden]), select, textarea, summary, [contenteditable]:not([contenteditable=false]), [role=button], [role=link], [role=checkbox], [role=radio], [role=switch], [role=tab]';
  const clean = (value, length = 160) => String(value ?? "").replace(/\s+/g, " ").trim().slice(0, length);
  const label = (node) => clean(
    node.getAttribute("aria-label") ||
    Array.from(node.labels ?? [], (label) => label.innerText).join(" ") ||
    node.innerText || node.getAttribute("title") || node.getAttribute("placeholder")
  );
  const usable = (node) => {
    if (!node.isConnected || node.matches(":disabled") ||
        node.closest("[inert], [aria-hidden=true], [aria-disabled=true]") ||
        !node.getClientRects().length) return false;
    const style = getComputedStyle(node);
    return style.visibility === "visible" && style.pointerEvents !== "none" &&
      (typeof node.checkVisibility !== "function" || node.checkVisibility());
  };
  const kind = (node) => clean(node.getAttribute("role") || node.localName, 40);
  const failed = (error) => ({ error });
  const canSubmit = (form) => form && ["", "_self"].includes(form.target.toLowerCase()) &&
    /^https?:$/.test(new URL(form.action, location.href).protocol);
  const submitForm = (form) => {
    const submitter = Array.from(form.elements).find((element) =>
      element.type === "submit" && !element.matches(":disabled"));
    if (submitter && (submitter.hasAttribute("formaction") || submitter.hasAttribute("formtarget"))) {
      return failed("提交按钮有独立的表单地址或目标窗口，请核对后点击按钮");
    }
    HTMLFormElement.prototype.requestSubmit.call(form, submitter);
    return { ok: true };
  };
  // Keep the element identity and its action-relevant properties together.
  const signature = (node) => JSON.stringify([
    kind(node), label(node), node.name, node.type, node.href, node.getAttribute("target"),
    node.getAttribute("download"), node.getAttribute("formaction"), node.form?.action,
    node.form?.method, node.form?.target, node.readOnly, node.getAttribute("contenteditable")
  ]);

  if (request.kind === "check" || request.kind === "validate") {
    if (request.match === "url_contains") {
      return location.href.includes(request.value) ? { match: location.href.slice(0, 500) } : {};
    }
    let candidates;
    try {
      candidates = request.selector ? document.querySelectorAll(request.selector) : [document.body];
    } catch {
      return failed("CSS 选择器无效");
    }
    if (request.kind === "validate") return { ok: true };
    for (const node of candidates) {
      if (!node || !node.getClientRects().length || node.closest("[aria-hidden=true], [hidden]") ||
          getComputedStyle(node).visibility !== "visible" ||
          (typeof node.checkVisibility === "function" && !node.checkVisibility())) continue;
      if (request.match === "text_contains") {
        const text = clean(node.innerText ?? node.textContent, 250000);
        const offset = text.indexOf(clean(request.value, 500));
        if (offset >= 0) return { match: text.slice(Math.max(0, offset - 30), offset + request.value.length + 30) };
      } else if (request.match === "visible" || request.match === "enabled" && usable(node)) {
        return { match: label(node) || clean(node.textContent, 160) || request.selector };
      }
    }
    return {};
  }

  if (request.kind === "scroll_by") {
    window.scrollBy({ top: request.dy, behavior: "instant" });
    document[snapshotKey] = undefined;
    return { ok: true };
  }

  if (request.kind === "key") {
    const shifted = request.key === "Shift+Tab";
    const key = shifted ? "Tab" : request.key === "Space" ? " " : request.key;
    const focused = document.activeElement || document.body;
    const options = { key, shiftKey: shifted, bubbles: true, cancelable: true, composed: true };
    document[snapshotKey] = undefined;
    if (focused.dispatchEvent(new KeyboardEvent("keydown", options)) && focused.isConnected) {
      if (key === "Tab") {
        const tabStops = Array.from(document.querySelectorAll(controls + ", [tabindex]"))
          .filter((node) => node.tabIndex >= 0 && usable(node))
          .sort((left, right) => (left.tabIndex || Infinity) - (right.tabIndex || Infinity) || 0);
        const current = tabStops.indexOf(focused);
        const next = current < 0 ? (shifted ? tabStops.length - 1 : 0)
          : current + (shifted ? -1 : 1);
        tabStops[next]?.focus();
      } else if (key === "Enter" || key === " ") {
        const button = focused.matches("button, [role=button], input[type=button], input[type=submit], summary");
        const checkable = focused.matches("input[type=checkbox], input[type=radio], [role=checkbox], [role=radio]");
        if (usable(focused) && (button || key === " " && checkable ||
            key === "Enter" && focused.matches("a[href]") && /^https?:$/.test(focused.protocol))) {
          focused.click();
        } else if (key === "Enter" && focused.matches("input:not([type=file])") && canSubmit(focused.form)) {
          const submission = submitForm(focused.form);
          if (submission.error) return submission;
        } else if (key === " " && !focused.matches("input, textarea, [contenteditable=true]")) {
          window.scrollBy({ top: Math.max(0, innerHeight - 40), behavior: "instant" });
        }
      } else if (key === "Escape") {
        const dialog = Array.from(document.querySelectorAll("dialog[open]")).at(-1);
        if (dialog && dialog.dispatchEvent(new Event("cancel", { cancelable: true }))) dialog.close();
      } else if (focused.matches("input, textarea, select, [contenteditable=true]") &&
          !["PageDown", "PageUp"].includes(key)) {
        if (focused.selectionStart !== null && Number.isInteger(focused.selectionStart) &&
            ["ArrowLeft", "ArrowRight", "Home", "End"].includes(key)) {
          const position = key === "Home" ? 0 : key === "End" ? focused.value.length :
            key === "ArrowLeft" ? Math.max(0, focused.selectionStart - 1) :
              Math.min(focused.value.length, focused.selectionEnd + 1);
          focused.setSelectionRange(position, position);
        }
      } else if (key === "Home" || key === "End") {
        window.scrollTo({ top: key === "Home" ? 0 : document.documentElement.scrollHeight, behavior: "instant" });
      } else {
        const amount = { ArrowUp: -40, ArrowDown: 40, PageUp: -innerHeight, PageDown: innerHeight }[key];
        if (amount) window.scrollBy({ top: amount, behavior: "instant" });
      }
    }
    (document.activeElement || focused).dispatchEvent(new KeyboardEvent("keyup", options));
    return { ok: true };
  }

  if (request.kind === "snapshot" || request.kind === "extract") {
    const root = request.kind === "extract"
      ? document.querySelector("main, [role=main], article") || document.body
      : document.body;
    const result = {
      title: document.title.slice(0, 250),
      url: location.href,
      text: (root?.innerText || "").trim().slice(0, 12000),
      controls: [],
    };
    if (request.kind === "extract") return result;
    const onScreen = [];
    const offScreen = [];
    for (const node of document.querySelectorAll(controls)) {
      if (!usable(node)) continue;
      const rect = node.getBoundingClientRect();
      if (rect.bottom > 0 && rect.top < innerHeight && rect.right > 0 && rect.left < innerWidth) {
        onScreen.push(node);
        if (onScreen.length === request.limit) break;
      } else if (offScreen.length < request.limit) {
        offScreen.push(node);
      }
    }
    const references = new Map();
    for (const node of [...onScreen, ...offScreen].slice(0, request.limit)) {
      const index = request.first + references.size;
      references.set(index, { node, signature: signature(node) });
      const item = { index, kind: kind(node), label: clean(label(node), 100) };
      if (node.localName === "input") item.kind = `input/${node.type}`;
      if (node.localName === "select") {
        item.options = Array.from(node.options).slice(0, 5).map((option) => clean(option.label, 40));
        item.selected = clean(node.selectedOptions[0]?.label, 40);
      }
      result.controls.push(item);
    }
    document[snapshotKey] = { url: location.href, references };
    return result;
  }

  const snapshot = document[snapshotKey];
  const reference = snapshot?.url === location.href && snapshot.references.get(request.index);
  if (!reference || !reference.node.isConnected || !reference.node.matches(controls) ||
      reference.signature !== signature(reference.node)) {
    return failed("页面或元素已变化，请重新取得页面快照");
  }
  const { node } = reference;
  if (request.kind === "ready") return usable(node) ? { match: "ready" } : {};
  if (!usable(node)) return failed("原来的元素目前不可操作，请重新取得页面快照");
  if (request.kind === "scroll") {
    node.scrollIntoView({ block: "center", inline: "nearest", behavior: "instant" });
    return { ok: true };
  }

  if (request.kind === "click") {
    if (request.keepSnapshot && (node.closest("a[href]") || node.form && node.type === "submit")) {
      return failed("打开链接或提交表单的点击必须放在批量操作的最后一步");
    }
    if (node.localName === "input" && node.type === "file") {
      return failed("请选择网页中的文件，浏览器工具无法代选本机文件");
    }
    if (node.hasAttribute("download")) return failed("此链接用于下载文件，请用 browser_download");
    if (node.target && !["_self", "_parent", "_top"].includes(node.target.toLowerCase())) {
      const address = node.href && /^https?:$/.test(node.protocol) ? new URL(node.href) : null;
      if (address && !address.username && !address.password) {
        return failed(`此链接会打开新窗口，请直接打开：${address.href.slice(0, 2048)}`);
      }
      return failed("此链接会打开新窗口");
    }
    if (node.href && !["http:", "https:"].includes(node.protocol)) return failed("此链接无法在浏览器中打开");
    if (!request.keepSnapshot) document[snapshotKey] = undefined;
    node.click();
    return { ok: true };
  }

  if (request.kind === "download_link" || request.kind === "download_start") {
    const link = node.closest("a[href]");
    if (!link || !/^https?:$/.test(link.protocol) || link.username || link.password) {
      return failed("只能下载快照中可直接打开的 HTTP(S) 文件链接");
    }
    const address = new URL(link.href);
    address.hash = "";
    if (request.kind === "download_link") return { url: address.href };
    if (request.url !== address.href) return failed("下载链接已变化，请重新取得页面快照");

    const anchor = document.createElement("a");
    const frame = document.createElement("iframe");
    frame.name = request.frame;
    frame.hidden = true;
    anchor.href = address.href;
    anchor.download = link.getAttribute("download") || "";
    anchor.target = frame.name;
    anchor.hidden = true;
    document.body.append(frame, anchor);
    anchor.click();
    anchor.remove();
    return { ok: true };
  }

  if (request.kind === "select") {
    if (!(node instanceof HTMLSelectElement)) return failed("此元素不是下拉框");
    const available = Array.from(node.options).filter((option) => !option.disabled && !option.closest("optgroup:disabled"));
    const byValue = available.filter((option) => option.value === request.value);
    const matches = byValue.length ? byValue : available.filter((option) => clean(option.label, 2048) === request.value.trim());
    if (matches.length !== 1) return failed("找不到唯一可选的下拉选项");
    if (!request.keepSnapshot) document[snapshotKey] = undefined;
    node.selectedIndex = matches[0].index;
    node.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    node.dispatchEvent(new Event("change", { bubbles: true }));
    return { ok: true };
  }

  if (request.kind === "type") {
    const isInput = node instanceof HTMLInputElement &&
      /^(text|email|password|search|tel|url|number)$/.test(node.type);
    const isTextarea = node instanceof HTMLTextAreaElement;
    if ((!isInput && !isTextarea && !node.isContentEditable) || node.readOnly) {
      return failed("此元素不能输入文字");
    }
    const form = node.form;
    if (request.submit && !canSubmit(form)) {
      return failed("此输入框没有可在当前网页提交的表单");
    }
    if (!request.keepSnapshot) document[snapshotKey] = undefined;
    node.focus();
    if (isInput || isTextarea) {
      const prototype = isInput ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
      Object.getOwnPropertyDescriptor(prototype, "value").set.call(node, request.text);
    } else {
      node.textContent = request.text;
    }
    node.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, inputType: "insertReplacementText" }));
    node.dispatchEvent(new Event("change", { bubbles: true }));
    if (request.submit) {
      if (!form.isConnected || node.form !== form || !canSubmit(form)) return failed("表单已变化，文字已填写，请核对后再提交");
      return submitForm(form);
    }
    return { ok: true };
  }

  return failed("不支持此浏览器操作");
}
