/**
 * Android 端自定义下拉选择框增强器。
 *
 * Android WebView 原生 <select> 在部分机型/系统下使用锚定弹层（ListPopupWindow），
 * 当列表已展开时再次点击下拉框本身，弹层会因外部点击先关闭，紧接着点击事件穿透到
 * <select> 导致列表闪一下后立即重新展开。
 *
 * 本模块在 Android 端用自绘浮层菜单无缝接管指定 <select>（仍以原 <select> 为唯一
 * 数据源与 change 事件载体），保证：
 * - 列表已展开时再次点击下拉框或对应标签，直接稳定收起且不闪烁；
 * - 点击外部区域、画布或按系统返回键均可干净收起；
 * - 动态增删 <option>、修改 .value 或切换 .hidden 均自动同步。
 */

export type MobileSelectVariant = "form" | "player";

export interface MobileSelectTarget {
  select: HTMLSelectElement;
  variant: MobileSelectVariant;
}

export interface MobileSelectControllerOptions {
  onBeforeOpen?: (variant: MobileSelectVariant) => void;
  onClose?: (variant: MobileSelectVariant) => void;
  /** 返回 true 时跳过本次 pointerdown 外部关闭，由调用方（如远控画布 touchstart）统一收起并拦截点击穿透。 */
  shouldDeferOutsideClose?: (target: Node, variant: MobileSelectVariant) => boolean;
}

export interface MobileSelectController {
  attach: (target: MobileSelectTarget) => void;
  isOpen: () => boolean;
  isOpenVariant: (variant: MobileSelectVariant) => boolean;
  close: () => void;
  syncAll: () => void;
}

interface SelectEntry {
  select: HTMLSelectElement;
  variant: MobileSelectVariant;
  trigger: HTMLButtonElement;
  labelSpan: HTMLSpanElement;
  wrappingLabel: HTMLLabelElement | null;
  observer: MutationObserver;
}

function createChevronSvg(): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "nd-select-chevron");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.7");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", "M4.5 6.2L8 9.8L11.5 6.2");
  svg.appendChild(path);
  return svg;
}

function createCheckSvg(): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "nd-select-check");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.8");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", "M3.5 8.5L6.5 11.5L12.5 4.8");
  svg.appendChild(path);
  return svg;
}

export function createMobileSelectController(
  options: MobileSelectControllerOptions = {},
): MobileSelectController {
  const entries = new Map<HTMLSelectElement, SelectEntry>();
  let activeEntry: SelectEntry | null = null;
  let menuEl: HTMLDivElement | null = null;

  function ensureMenuEl(): HTMLDivElement {
    if (!menuEl) {
      menuEl = document.createElement("div");
      menuEl.className = "nd-select-menu hidden";
      menuEl.setAttribute("role", "listbox");
      document.body.appendChild(menuEl);
    }
    return menuEl;
  }

  function syncEntry(entry: SelectEntry): void {
    const { select, trigger, labelSpan } = entry;
    const selectedOpt =
      select.selectedOptions[0] ??
      Array.from(select.options).find((o) => o.value === select.value) ??
      select.options[0];
    labelSpan.textContent = selectedOpt?.textContent?.trim() || "";
    trigger.disabled = select.disabled;
    trigger.classList.toggle("hidden", select.classList.contains("hidden"));
    const title = select.getAttribute("title");
    if (title) trigger.title = title;
    const ariaLabel = select.getAttribute("aria-label");
    if (ariaLabel) trigger.setAttribute("aria-label", ariaLabel);
    if (activeEntry === entry && (select.classList.contains("hidden") || select.disabled)) {
      close();
    }
  }

  function close(): void {
    if (!activeEntry) return;
    const closing = activeEntry;
    activeEntry = null;
    closing.trigger.classList.remove("is-open");
    closing.trigger.setAttribute("aria-expanded", "false");
    closing.trigger.blur();
    if (menuEl) {
      menuEl.classList.add("hidden");
      menuEl.replaceChildren();
    }
    options.onClose?.(closing.variant);
  }

  function positionMenu(menu: HTMLDivElement, entry: SelectEntry): void {
    const rect = entry.trigger.getBoundingClientRect();
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const margin = 10;

    menu.style.top = "";
    menu.style.bottom = "";
    menu.style.left = "";
    menu.style.width = "";
    menu.style.maxHeight = "";

    if (entry.variant === "player") {
      const width = Math.min(Math.max(rect.width + 44, 210), vw - margin * 2);
      const centerX = rect.left + rect.width / 2;
      const left = Math.min(Math.max(margin, centerX - width / 2), vw - width - margin);
      const bottom = Math.max(margin, vh - rect.top + 8);
      const maxHeight = Math.max(120, Math.min(280, rect.top - margin * 2));
      menu.style.width = `${Math.round(width)}px`;
      menu.style.left = `${Math.round(left)}px`;
      menu.style.bottom = `${Math.round(bottom)}px`;
      menu.style.maxHeight = `${Math.round(maxHeight)}px`;
    } else {
      const width = Math.min(Math.max(rect.width, 180), vw - margin * 2);
      const left = Math.min(Math.max(margin, rect.left), vw - width - margin);
      const spaceBelow = vh - rect.bottom - margin;
      const spaceAbove = rect.top - margin;
      menu.style.width = `${Math.round(width)}px`;
      menu.style.left = `${Math.round(left)}px`;
      if (spaceBelow >= 160 || spaceBelow >= spaceAbove) {
        menu.style.top = `${Math.round(rect.bottom + 6)}px`;
        menu.style.maxHeight = `${Math.round(Math.max(120, Math.min(300, spaceBelow - 6)))}px`;
      } else {
        menu.style.bottom = `${Math.round(vh - rect.top + 6)}px`;
        menu.style.maxHeight = `${Math.round(Math.max(120, Math.min(300, spaceAbove - 6)))}px`;
      }
    }
  }

  function open(entry: SelectEntry): void {
    if (entry.select.disabled || entry.select.options.length === 0) return;
    if (activeEntry === entry) {
      close();
      return;
    }
    close();
    options.onBeforeOpen?.(entry.variant);

    const menu = ensureMenuEl();
    menu.className = `nd-select-menu is-${entry.variant}`;
    menu.replaceChildren();

    const currentValue = entry.select.value;
    for (const opt of Array.from(entry.select.options)) {
      const item = document.createElement("button");
      item.type = "button";
      item.className = "nd-select-option";
      item.setAttribute("role", "option");
      const selected = opt.value === currentValue;
      if (selected) item.classList.add("is-selected");
      item.setAttribute("aria-selected", String(selected));
      item.disabled = opt.disabled;

      const text = document.createElement("span");
      text.className = "nd-select-option-label";
      text.textContent = opt.textContent?.trim() || opt.value;

      item.append(text, createCheckSvg());
      item.addEventListener("click", (event) => {
        event.preventDefault();
        event.stopPropagation();
        if (opt.disabled) return;
        const changed = entry.select.value !== opt.value;
        entry.select.value = opt.value;
        syncEntry(entry);
        close();
        if (changed) {
          entry.select.dispatchEvent(new Event("change", { bubbles: true }));
        }
      });
      menu.appendChild(item);
    }

    activeEntry = entry;
    entry.trigger.classList.add("is-open");
    entry.trigger.setAttribute("aria-expanded", "true");
    positionMenu(menu, entry);
  }

  // 点击外部区域时立即收起；点击当前下拉框或其所属 label 时交由按钮 click 自行切换，杜绝“先关后开”闪烁。
  const handleOutsidePress = (event: Event): void => {
    if (!activeEntry || !menuEl) return;
    const target = event.target as Node | null;
    if (!target) {
      close();
      return;
    }
    if (menuEl.contains(target)) return;
    if (activeEntry.trigger.contains(target)) return;
    if (activeEntry.wrappingLabel?.contains(target)) return;
    if (options.shouldDeferOutsideClose?.(target, activeEntry.variant)) return;
    close();
  };

  document.addEventListener("pointerdown", handleOutsidePress, true);
  window.addEventListener("resize", close);
  window.addEventListener(
    "scroll",
    (event) => {
      if (!activeEntry || !menuEl) return;
      const target = event.target as Node | null;
      if (target && menuEl.contains(target)) return;
      close();
    },
    true,
  );

  function attach(target: MobileSelectTarget): void {
    const { select, variant } = target;
    if (entries.has(select)) return;

    select.classList.add("nd-native-select-hidden");
    select.tabIndex = -1;
    select.setAttribute("aria-hidden", "true");

    const trigger = document.createElement("button");
    trigger.type = "button";
    trigger.className =
      variant === "player"
        ? "nd-select-trigger is-player"
        : "nd-select-trigger is-form";
    trigger.setAttribute("aria-haspopup", "listbox");
    trigger.setAttribute("aria-expanded", "false");

    const labelSpan = document.createElement("span");
    labelSpan.className = "nd-select-value";
    trigger.append(labelSpan, createChevronSvg());

    select.insertAdjacentElement("afterend", trigger);

    const wrappingLabel = select.closest("label");

    const entry: SelectEntry = {
      select,
      variant,
      trigger,
      labelSpan,
      wrappingLabel,
      observer: new MutationObserver(() => syncEntry(entry)),
    };

    entry.observer.observe(select, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["class", "disabled", "title", "aria-label"],
    });

    // 拦截对 select.value 的程序化赋值，保持自定义按钮显示文案始终同步。
    const protoDesc = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value");
    if (protoDesc?.get && protoDesc?.set) {
      Object.defineProperty(select, "value", {
        configurable: true,
        get() {
          return protoDesc.get!.call(this);
        },
        set(next: string) {
          protoDesc.set!.call(this, next);
          syncEntry(entry);
        },
      });
    }

    // 防止在 label 点击穿透等极端情况下误触原生 select 弹层。
    select.addEventListener("mousedown", (event) => event.preventDefault());
    select.addEventListener("click", (event) => event.preventDefault());
    select.addEventListener("change", () => syncEntry(entry));

    trigger.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
      if (activeEntry === entry) {
        close();
      } else {
        open(entry);
      }
    });

    // 若外层由 <label> 包裹（如设置页表单项），拦截 label 空白/标题点击并路由到自定义切换，
    // 防止浏览器把 label 点击转发给已隐藏的原生 <select>。
    if (wrappingLabel) {
      wrappingLabel.addEventListener("click", (event) => {
        const node = event.target as Node | null;
        if (node && trigger.contains(node)) return;
        event.preventDefault();
        if (activeEntry === entry) {
          close();
        } else {
          open(entry);
        }
      });
    }

    entries.set(select, entry);
    syncEntry(entry);
  }

  return {
    attach,
    isOpen: () => activeEntry !== null,
    isOpenVariant: (variant: MobileSelectVariant) => activeEntry?.variant === variant,
    close,
    syncAll: () => {
      for (const entry of entries.values()) {
        syncEntry(entry);
      }
    },
  };
}
