import {
  type AppInfo,
  type HostSnapshot,
  type Settings,
  isTauri,
  openReceiveDir,
} from "./api";
import {
  type TransferBatchItem,
  type TransferEntry,
  collectDroppedEntries,
  collectInputFiles,
  formatBytes,
} from "./transfer";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`页面缺少元素 #${id}`);
  return node as unknown as T;
}

export interface TransfersPanelOptions {
  getAppInfo: () => AppInfo | null;
  getSettings: () => Settings;
  getSnapshot: () => HostSnapshot | null;
  getSendBatches: () => TransferBatchItem[];
  getReceiveItems: () => Map<number, TransferBatchItem>;
  getReceivedTexts: () => string[];
  onSendEntries: (entries: TransferEntry[]) => void;
  onCancelSendBatch: (batchId: number) => void;
  onClearReceivedTexts: () => void;
  toast: (message: string, kind?: "info" | "error") => void;
}

export interface TransfersPanelController {
  render: () => void;
}

export function createTransfersPanel(options: TransfersPanelOptions): TransfersPanelController {
  const dom = {
    summaryBadge: el<HTMLSpanElement>("transferSummaryBadge"),
    kpiTransferDot: el<HTMLSpanElement>("kpiTransferDot"),
    kpiTransferFiles: el<HTMLSpanElement>("kpiTransferFiles"),
    kpiTransferActiveSub: el<HTMLSpanElement>("kpiTransferActiveSub"),
    kpiTransferTexts: el<HTMLSpanElement>("kpiTransferTexts"),
    kpiTransferConnDot: el<HTMLSpanElement>("kpiTransferConnDot"),
    kpiTransferConnState: el<HTMLSpanElement>("kpiTransferConnState"),
    hostFileBox: el<HTMLElement>("hostFileBox"),
    btnHostOpenDir: el<HTMLButtonElement>("btnHostOpenDir"),
    btnHostPickFiles: el<HTMLButtonElement>("btnHostPickFiles"),
    btnHostPickDir: el<HTMLButtonElement>("btnHostPickDir"),
    transferConnHint: el<HTMLSpanElement>("transferConnHint"),
    hostReceiveDir: el<HTMLElement>("hostReceiveDir"),
    hostTransferEmpty: el<HTMLDivElement>("hostTransferEmpty"),
    hostTransferList: el<HTMLDivElement>("hostTransferList"),
    hostTextCount: el<HTMLSpanElement>("hostTextCount"),
    btnCopyReceivedText: el<HTMLButtonElement>("btnCopyReceivedText"),
    btnClearReceivedText: el<HTMLButtonElement>("btnClearReceivedText"),
    hostTextEmpty: el<HTMLDivElement>("hostTextEmpty"),
    hostTextList: el<HTMLDivElement>("hostTextList"),
    transferFooterHint: el<HTMLSpanElement>("transferFooterHint"),
    inputHostFiles: el<HTMLInputElement>("inputHostFiles"),
    inputHostDir: el<HTMLInputElement>("inputHostDir"),
  };

  function renderReceivedTexts(): void {
    const receivedTexts = options.getReceivedTexts();
    const count = receivedTexts.length;
    dom.hostTextCount.textContent = String(count);
    dom.hostTextCount.classList.toggle("hidden", count === 0);
    dom.btnCopyReceivedText.classList.toggle("hidden", count === 0);
    dom.btnClearReceivedText.classList.toggle("hidden", count === 0);
    dom.hostTextEmpty.classList.toggle("hidden", count > 0);
    dom.hostTextList.classList.toggle("hidden", count === 0);
    dom.hostTextList.replaceChildren();

    for (const text of receivedTexts) {
      const item = document.createElement("button");
      item.type = "button";
      item.className = "received-text-item";
      item.textContent = text;
      item.title = "点击复制该文本";
      item.addEventListener("click", () => {
        void navigator.clipboard
          ?.writeText(text)
          .then(() => options.toast("已复制收到的文本"))
          .catch(() => options.toast("无法访问剪贴板", "error"));
      });
      dom.hostTextList.appendChild(item);
    }
  }

  function render(): void {
    const snapshot = options.getSnapshot();
    const settings = options.getSettings();
    const appInfo = options.getAppInfo();
    const connected = Boolean(isTauri && snapshot?.running && snapshot?.connected);

    dom.btnHostPickFiles.classList.toggle("hidden", !connected);
    dom.btnHostPickDir.classList.toggle("hidden", !connected);
    dom.kpiTransferConnState.textContent = connected ? "已连接" : "未连接";
    dom.kpiTransferConnDot.className = `kpi-dot ${connected ? "ok" : ""}`;
    dom.transferConnHint.textContent = connected
      ? `主控端：${snapshot?.client ?? "已接入"}`
      : "等待主控端连接";
    dom.transferFooterHint.textContent = connected
      ? "可将文件或文件夹直接拖入此区域发送给主控端"
      : "主控端连接后即可双向收发文件与文件夹";

    const receiveDir =
      settings.download_dir.trim() || appInfo?.default_download_dir || "下载/NearDesk";
    dom.hostReceiveDir.textContent = receiveDir;
    dom.hostReceiveDir.title = receiveDir;

    const sends = options.getSendBatches();
    const receives = Array.from(options.getReceiveItems().values()).reverse();
    const totalCount = sends.length + receives.length;

    dom.hostTransferEmpty.classList.toggle("hidden", totalCount > 0);
    dom.hostTransferList.classList.toggle("hidden", totalCount === 0);
    dom.hostTransferList.replaceChildren();

    let hasActive = false;
    let activeCount = 0;

    const appendRow = (item: TransferBatchItem, onCancel?: () => void): void => {
      if (item.status === "active") {
        hasActive = true;
        activeCount += 1;
      }

      const row = document.createElement("div");
      row.className = "transfer-item";

      const top = document.createElement("div");
      top.className = "transfer-top";

      const name = document.createElement("span");
      name.className = "transfer-name";
      name.textContent = `${item.direction === "send" ? "↑" : "↓"} ${item.name}`;
      name.title = item.savedPath ? `${item.name}\n保存位置：${item.savedPath}` : item.name;
      top.appendChild(name);

      if (item.status === "active" && item.direction === "send" && onCancel) {
        const cancelBtn = document.createElement("button");
        cancelBtn.type = "button";
        cancelBtn.className = "mini-link";
        cancelBtn.textContent = "取消";
        cancelBtn.addEventListener("click", onCancel);
        top.appendChild(cancelBtn);
      }

      const bar = document.createElement("div");
      bar.className = "transfer-bar";
      const fill = document.createElement("div");
      const pct =
        item.status === "done"
          ? 100
          : item.totalBytes > 0
            ? Math.min(100, Math.round((item.doneBytes / item.totalBytes) * 100))
            : 0;
      fill.className = `transfer-bar-fill ${item.status === "done" ? "done" : item.status === "error" || item.status === "cancelled" ? "error" : ""}`;
      fill.style.width = `${pct}%`;
      bar.appendChild(fill);

      const meta = document.createElement("div");
      meta.className = `transfer-meta ${item.status === "error" ? "error" : ""}`;
      const left = document.createElement("span");
      const right = document.createElement("span");
      if (item.status === "active") {
        left.textContent =
          item.totalFiles > 1 ? `${item.doneFiles}/${item.totalFiles} 项` : "传输中";
        right.textContent =
          item.totalBytes > 0
            ? `${formatBytes(item.doneBytes)} / ${formatBytes(item.totalBytes)}`
            : "";
      } else if (item.status === "done") {
        left.textContent = item.totalFiles > 1 ? `已完成 ${item.totalFiles} 项` : "已完成";
        right.textContent = item.totalBytes > 0 ? formatBytes(item.totalBytes) : "";
      } else if (item.status === "cancelled") {
        left.textContent = "已取消";
        right.textContent = "";
      } else {
        left.textContent = item.error ? `失败：${item.error}` : "传输失败";
        right.textContent = "";
      }
      meta.append(left, right);

      row.append(top, bar, meta);
      dom.hostTransferList.appendChild(row);
    };

    for (const item of sends.slice(0, 12)) {
      appendRow(item, () => options.onCancelSendBatch(item.id));
    }
    for (const item of receives.slice(0, 12)) {
      appendRow(item);
    }

    renderReceivedTexts();

    const textCount = options.getReceivedTexts().length;
    dom.kpiTransferFiles.textContent = String(totalCount);
    dom.kpiTransferTexts.textContent = String(textCount);
    dom.kpiTransferDot.className = `kpi-dot ${hasActive ? "accent" : totalCount > 0 ? "ok" : ""}`;
    dom.kpiTransferActiveSub.textContent = hasActive
      ? `正在传输 ${activeCount} 项任务`
      : totalCount > 0
        ? "历史收发记录已完成"
        : "当前无进行中任务";

    const allCount = totalCount + textCount;
    if (hasActive) {
      dom.summaryBadge.textContent = "传输中";
      dom.summaryBadge.className = "badge busy";
    } else if (allCount > 0) {
      dom.summaryBadge.textContent = `${allCount} 条记录`;
      dom.summaryBadge.className = "badge on";
    } else {
      dom.summaryBadge.textContent = "暂无记录";
      dom.summaryBadge.className = "badge";
    }
  }

  dom.btnHostOpenDir.addEventListener("click", () => {
    void openReceiveDir(options.getSettings().download_dir).catch((err) =>
      options.toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });

  dom.btnCopyReceivedText.addEventListener("click", () => {
    const latest = options.getReceivedTexts()[0];
    if (!latest) return;
    void navigator.clipboard
      ?.writeText(latest)
      .then(() => options.toast("已复制最新文本"))
      .catch(() => options.toast("无法访问剪贴板", "error"));
  });

  dom.btnClearReceivedText.addEventListener("click", () => {
    options.onClearReceivedTexts();
  });

  dom.btnHostPickFiles.addEventListener("click", () => dom.inputHostFiles.click());
  dom.btnHostPickDir.addEventListener("click", () => dom.inputHostDir.click());

  dom.inputHostFiles.addEventListener("change", () => {
    if (dom.inputHostFiles.files) {
      options.onSendEntries(collectInputFiles(dom.inputHostFiles.files));
      dom.inputHostFiles.value = "";
    }
  });

  dom.inputHostDir.addEventListener("change", () => {
    if (dom.inputHostDir.files) {
      options.onSendEntries(collectInputFiles(dom.inputHostDir.files));
      dom.inputHostDir.value = "";
    }
  });

  const isFileDrag = (event: DragEvent): boolean =>
    Boolean(event.dataTransfer?.types && Array.from(event.dataTransfer.types).includes("Files"));

  dom.hostFileBox.addEventListener("dragover", (event) => {
    if (!options.getSnapshot()?.connected || !isFileDrag(event)) return;
    event.preventDefault();
    dom.hostFileBox.classList.add("drag-over");
  });

  dom.hostFileBox.addEventListener("dragleave", (event) => {
    if (event.relatedTarget instanceof Node && dom.hostFileBox.contains(event.relatedTarget)) {
      return;
    }
    dom.hostFileBox.classList.remove("drag-over");
  });

  dom.hostFileBox.addEventListener("drop", (event) => {
    dom.hostFileBox.classList.remove("drag-over");
    if (!options.getSnapshot()?.connected || !event.dataTransfer) return;
    event.preventDefault();
    void collectDroppedEntries(event.dataTransfer)
      .then((entries) => options.onSendEntries(entries))
      .catch((err) => options.toast(err instanceof Error ? err.message : String(err), "error"));
  });

  return {
    render,
  };
}
