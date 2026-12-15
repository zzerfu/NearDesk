import { getCurrentWindow } from "@tauri-apps/api/window";
import "./styles.css";
import {
  type AppInfo,
  type HostSnapshot,
  type Settings,
  broadcastTransfersEvent,
  defaultSettings,
  getAppInfo,
  hostSendFileChunk,
  hostSendFileControl,
  hostStatus,
  isTauri,
  loadSettings,
  onSessionEvent,
  onSettingsSaved,
  onTransfersEvent,
  openReceiveDir,
} from "./api";
import { bindAuxWindowThemeSync } from "./theme-sync";
import {
  type TransferBatchItem,
  type TransferEntry,
  FileSendQueue,
  collectDroppedEntries,
  collectInputFiles,
  formatBytes,
} from "./transfer";
import { bindReliableWindowDrag } from "./window-drag";

function el<T extends Element>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`缺少元素 #${id}`);
  return node as unknown as T;
}

const dom = {
  titlebar: el<HTMLElement>("transfersTitlebar"),
  winControlsMac: el<HTMLDivElement>("winControlsMac"),
  btnMacClose: el<HTMLButtonElement>("btnMacClose"),
  winControlsWin: el<HTMLDivElement>("winControlsWin"),
  btnWinClose: el<HTMLButtonElement>("btnWinClose"),
  summaryBadge: el<HTMLSpanElement>("transferSummaryBadge"),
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
  btnDone: el<HTMLButtonElement>("btnTransfersDone"),
  inputHostFiles: el<HTMLInputElement>("inputHostFiles"),
  inputHostDir: el<HTMLInputElement>("inputHostDir"),
};

interface MainTransfersSyncPayload {
  connected: boolean;
  client: string | null;
  sendBatches: TransferBatchItem[];
  receiveItems: TransferBatchItem[];
  receivedTexts?: string[];
}

let appInfo: AppInfo | null = null;
let settings: Settings = { ...defaultSettings };
let snapshot: HostSnapshot | null = null;
let localSender: FileSendQueue | null = null;
let localSendBatches: TransferBatchItem[] = [];
let mainSendBatches: TransferBatchItem[] = [];
const receiveItems = new Map<number, TransferBatchItem>();
let receivedTexts: string[] = [];

function toast(message: string, kind: "info" | "error" = "info"): void {
  const node = document.createElement("div");
  node.className = `toast ${kind}`;
  node.textContent = message;
  document.body.appendChild(node);
  window.setTimeout(() => node.classList.add("show"), 16);
  window.setTimeout(() => {
    node.classList.remove("show");
    window.setTimeout(() => node.remove(), 220);
  }, kind === "error" ? 4200 : 2500);
}

function showWindowControls(osName: string): void {
  if (!isTauri) return;
  const isMac = osName === "macos";
  document.documentElement.classList.toggle("platform-macos", isMac);
  dom.winControlsMac.classList.toggle("hidden", !isMac);
  dom.winControlsWin.classList.toggle("hidden", isMac);
}

function hideWindow(): void {
  if (isTauri) {
    void getCurrentWindow().close();
  } else {
    window.close();
  }
}

function createLocalSender(): FileSendQueue {
  // 主窗口使用 200000 起的偶数 ID，传输窗口使用 2 起的偶数 ID，彻底避免两处发起发送时 ID 冲突。
  return new FileSendQueue(
    2,
    {
      sendOffer: async (transferId, path, size, isDir) => {
        await hostSendFileControl({
          t: "file_offer",
          transfer_id: transferId,
          path,
          size,
          is_dir: isDir,
        });
      },
      sendChunk: async (transferId, offset, eof, data) => {
        await hostSendFileChunk(transferId, offset, eof, data);
      },
      sendCancel: async (transferId) => {
        await hostSendFileControl({ t: "file_cancel", transfer_id: transferId });
      },
      getBufferedAmount: () => 0,
    },
    (batches) => {
      localSendBatches = batches;
      void broadcastTransfersEvent("neardesk-transfers-window-batches", batches).catch(
        () => undefined,
      );
      render();
    },
  );
}

function sendEntries(entries: TransferEntry[]): void {
  if (entries.length === 0) return;
  if (!snapshot?.connected) {
    toast("当前没有主控端连接", "error");
    return;
  }
  localSender ??= createLocalSender();
  const batch = localSender.enqueue(entries);
  if (batch) {
    toast(`开始发送：${batch.name}`);
  }
}

function renderReceivedTexts(): void {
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
        .then(() => toast("已复制收到的文本"))
        .catch(() => toast("无法访问剪贴板", "error"));
    });
    dom.hostTextList.appendChild(item);
  }
}

function pushReceivedText(text: string): void {
  if (!text) return;
  receivedTexts.unshift(text);
  if (receivedTexts.length > 20) {
    receivedTexts.length = 20;
  }
  render();
}

function render(): void {
  const connected = Boolean(isTauri && snapshot?.running && snapshot?.connected);
  dom.btnHostPickFiles.classList.toggle("hidden", !connected);
  dom.btnHostPickDir.classList.toggle("hidden", !connected);
  dom.transferConnHint.textContent = connected
    ? `已连接：${snapshot?.client ?? "主控端"}`
    : "等待主控端连接";
  dom.transferFooterHint.textContent = connected
    ? "可将文件或文件夹直接拖入此窗口发送给主控端"
    : "主控端连接后即可双向收发文件与文件夹";

  const receiveDir =
    settings.download_dir.trim() || appInfo?.default_download_dir || "下载/NearDesk";
  dom.hostReceiveDir.textContent = receiveDir;
  dom.hostReceiveDir.title = receiveDir;

  const combinedSends: Array<{ item: TransferBatchItem; source: "local" | "main" }> = [
    ...localSendBatches.map((item) => ({ item, source: "local" as const })),
    ...mainSendBatches.map((item) => ({ item, source: "main" as const })),
  ];
  const receives = Array.from(receiveItems.values()).reverse();
  const totalCount = combinedSends.length + receives.length;

  dom.hostTransferEmpty.classList.toggle("hidden", totalCount > 0);
  dom.hostTransferList.classList.toggle("hidden", totalCount === 0);
  dom.hostTransferList.replaceChildren();

  let hasActive = false;

  const appendRow = (item: TransferBatchItem, onCancel?: () => void): void => {
    if (item.status === "active") hasActive = true;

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

  for (const entry of combinedSends.slice(0, 12)) {
    appendRow(entry.item, () => {
      if (entry.source === "local") {
        localSender?.cancelBatch(entry.item.id);
      } else {
        void broadcastTransfersEvent("neardesk-transfers-cancel-main", entry.item.id);
      }
    });
  }
  for (const item of receives.slice(0, 12)) {
    appendRow(item);
  }

  renderReceivedTexts();

  const allCount = totalCount + receivedTexts.length;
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

async function bootstrap(): Promise<void> {
  if (isTauri) {
    document.documentElement.classList.add("is-tauri");
    const initialOs = /mac/i.test(navigator.userAgent) ? "macos" : "windows";
    showWindowControls(initialOs);
  }
  bindAuxWindowThemeSync();
  bindReliableWindowDrag(dom.titlebar, { allowMaximize: false });

  dom.btnMacClose.addEventListener("click", hideWindow);
  dom.btnWinClose.addEventListener("click", hideWindow);
  dom.btnDone.addEventListener("click", hideWindow);
  window.addEventListener("keydown", (event) => {
    if (event.key === "Escape") hideWindow();
  });

  dom.btnHostOpenDir.addEventListener("click", () => {
    void openReceiveDir(settings.download_dir).catch((err) =>
      toast(err instanceof Error ? err.message : String(err), "error"),
    );
  });
  dom.btnCopyReceivedText.addEventListener("click", () => {
    const latest = receivedTexts[0];
    if (!latest) return;
    void navigator.clipboard
      ?.writeText(latest)
      .then(() => toast("已复制最新文本"))
      .catch(() => toast("无法访问剪贴板", "error"));
  });
  dom.btnClearReceivedText.addEventListener("click", () => {
    receivedTexts = [];
    render();
    void broadcastTransfersEvent("neardesk-transfers-clear-texts", null).catch(() => undefined);
  });
  dom.btnHostPickFiles.addEventListener("click", () => dom.inputHostFiles.click());
  dom.btnHostPickDir.addEventListener("click", () => dom.inputHostDir.click());
  dom.inputHostFiles.addEventListener("change", () => {
    if (dom.inputHostFiles.files) {
      sendEntries(collectInputFiles(dom.inputHostFiles.files));
      dom.inputHostFiles.value = "";
    }
  });
  dom.inputHostDir.addEventListener("change", () => {
    if (dom.inputHostDir.files) {
      sendEntries(collectInputFiles(dom.inputHostDir.files));
      dom.inputHostDir.value = "";
    }
  });

  const isFileDrag = (event: DragEvent): boolean =>
    Boolean(event.dataTransfer?.types && Array.from(event.dataTransfer.types).includes("Files"));

  dom.hostFileBox.addEventListener("dragover", (event) => {
    if (!snapshot?.connected || !isFileDrag(event)) return;
    event.preventDefault();
    dom.hostFileBox.classList.add("drag-over");
  });
  dom.hostFileBox.addEventListener("dragleave", () => {
    dom.hostFileBox.classList.remove("drag-over");
  });
  dom.hostFileBox.addEventListener("drop", (event) => {
    dom.hostFileBox.classList.remove("drag-over");
    if (!snapshot?.connected || !event.dataTransfer) return;
    event.preventDefault();
    void collectDroppedEntries(event.dataTransfer)
      .then((entries) => sendEntries(entries))
      .catch((err) => toast(err instanceof Error ? err.message : String(err), "error"));
  });

  try {
    const [info, loaded, status] = await Promise.all([
      getAppInfo(),
      loadSettings(),
      hostStatus().catch(() => null),
    ]);
    appInfo = info;
    settings = loaded;
    snapshot = status;
    showWindowControls(info.os);
  } catch {
    /* 忽略初始化非致命异常 */
  }
  render();

  await onSettingsSaved((next) => {
    settings = next;
    render();
  });

  await onTransfersEvent<MainTransfersSyncPayload>("neardesk-transfers-sync", (payload) => {
    if (snapshot) {
      snapshot.connected = payload.connected;
      snapshot.client = payload.client;
    }
    mainSendBatches = payload.sendBatches ?? [];
    receiveItems.clear();
    for (const item of payload.receiveItems ?? []) {
      const transferId = -item.id;
      receiveItems.set(transferId, item);
    }
    if (Array.isArray(payload.receivedTexts)) {
      receivedTexts = payload.receivedTexts.slice(0, 20);
    }
    render();
  });

  await onSessionEvent((event) => {
    switch (event.type) {
      case "client_connected": {
        if (snapshot) {
          snapshot.running = true;
          snapshot.connected = true;
          snapshot.client = event.peer;
        }
        localSender?.reset();
        localSender = createLocalSender();
        localSendBatches = [];
        mainSendBatches = [];
        receiveItems.clear();
        void broadcastTransfersEvent("neardesk-transfers-window-batches", []).catch(
          () => undefined,
        );
        render();
        break;
      }
      case "client_disconnected": {
        if (snapshot) {
          snapshot.connected = false;
          snapshot.client = null;
        }
        localSender?.reset();
        localSender = null;
        for (const item of receiveItems.values()) {
          if (item.status === "active") {
            item.status = "cancelled";
          }
        }
        render();
        break;
      }
      case "text_received":
      case "clipboard": {
        pushReceivedText(event.text);
        break;
      }
      case "file_incoming": {
        receiveItems.set(event.transfer_id, {
          id: -event.transfer_id,
          direction: "receive",
          name: event.path,
          totalFiles: 1,
          doneFiles: 0,
          totalBytes: event.size,
          doneBytes: 0,
          status: "active",
        });
        render();
        break;
      }
      case "file_progress": {
        const item = receiveItems.get(event.transfer_id);
        if (item) {
          item.doneBytes = event.received_bytes;
          render();
        }
        break;
      }
      case "file_received": {
        const item = receiveItems.get(event.transfer_id);
        if (item) {
          item.doneFiles = 1;
          item.doneBytes = event.size;
          item.status = "done";
          item.savedPath = event.saved_path;
        } else {
          receiveItems.set(event.transfer_id, {
            id: -event.transfer_id,
            direction: "receive",
            name: event.path,
            totalFiles: 1,
            doneFiles: 1,
            totalBytes: event.size,
            doneBytes: event.size,
            status: "done",
            savedPath: event.saved_path,
          });
        }
        render();
        break;
      }
      case "file_failed": {
        const item = receiveItems.get(event.transfer_id);
        if (item) {
          item.status = "error";
          item.error = event.message;
          render();
        }
        break;
      }
      case "file_signal": {
        localSender?.handleSignal(
          event.message as {
            t: string;
            transfer_id?: number;
            received_bytes?: number;
            message?: string;
          },
        );
        break;
      }
      default:
        break;
    }
  });

  window.addEventListener("focus", () => {
    void hostStatus()
      .then((status) => {
        snapshot = status;
        render();
      })
      .catch(() => undefined);
    void broadcastTransfersEvent("neardesk-transfers-request-sync", null).catch(() => undefined);
  });

  void broadcastTransfersEvent("neardesk-transfers-request-sync", null).catch(() => undefined);
}

void bootstrap();
