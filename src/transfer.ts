/**
 * 文件与文件夹双向传输引擎（前端发送队列 + 拖拽目录递归收集）。
 *
 * - 支持单文件、多文件、嵌套文件夹与空文件夹；
 * - 采用 64 KiB 较细粒度分片顺序发送，结合接收端 FileAck 与 WebSocket bufferedAmount 施压，
 *   防止大块文件写入在共享 TCP 连接上阻塞实时画面与键鼠信令；
 * - 主控端使用奇数 transfer_id (1, 3, 5…)，被控端使用偶数 transfer_id (2, 4, 6…)，双向互不冲突。
 */

export const FILE_CHUNK_SIZE = 64 * 1024;
const MAX_UNACKED_BYTES = 1 * 1024 * 1024;
const MAX_WS_BUFFERED_BYTES = 1 * 1024 * 1024;

export interface TransferEntry {
  path: string;
  file: File | null;
  size: number;
  isDir: boolean;
}

export interface TransferBatchItem {
  id: number;
  direction: "send" | "receive";
  name: string;
  totalFiles: number;
  doneFiles: number;
  totalBytes: number;
  doneBytes: number;
  status: "active" | "done" | "error" | "cancelled";
  savedPath?: string;
  error?: string;
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx++;
  }
  return idx === 0 ? `${Math.round(value)} B` : `${value.toFixed(value >= 100 ? 0 : 1)} ${units[idx]}`;
}

export function collectInputFiles(files: FileList): TransferEntry[] {
  const out: TransferEntry[] = [];
  for (let i = 0; i < files.length; i++) {
    const file = files[i];
    const rel = (file as File & { webkitRelativePath?: string }).webkitRelativePath;
    out.push({
      path: rel && rel.length > 0 ? rel : file.name,
      file,
      size: file.size,
      isDir: false,
    });
  }
  return out;
}

interface FsEntry {
  isFile: boolean;
  isDirectory: boolean;
  name: string;
}

interface FsFileEntry extends FsEntry {
  file(success: (file: File) => void, error?: (err: DOMException) => void): void;
}

interface FsDirectoryReader {
  readEntries(success: (entries: FsEntry[]) => void, error?: (err: DOMException) => void): void;
}

interface FsDirectoryEntry extends FsEntry {
  createReader(): FsDirectoryReader;
}

async function readAllDirectoryEntries(dir: FsDirectoryEntry): Promise<FsEntry[]> {
  const reader = dir.createReader();
  const all: FsEntry[] = [];
  while (true) {
    const batch = await new Promise<FsEntry[]>((resolve, reject) => {
      reader.readEntries(resolve, reject);
    });
    if (batch.length === 0) break;
    all.push(...batch);
  }
  return all;
}

async function walkEntry(entry: FsEntry, prefix: string, out: TransferEntry[]): Promise<void> {
  const relPath = prefix ? `${prefix}/${entry.name}` : entry.name;
  if (entry.isFile) {
    const file = await new Promise<File>((resolve, reject) => {
      (entry as FsFileEntry).file(resolve, reject);
    });
    out.push({
      path: relPath,
      file,
      size: file.size,
      isDir: false,
    });
    return;
  }

  if (entry.isDirectory) {
    const children = await readAllDirectoryEntries(entry as FsDirectoryEntry);
    if (children.length === 0) {
      out.push({
        path: relPath,
        file: null,
        size: 0,
        isDir: true,
      });
      return;
    }
    for (const child of children) {
      await walkEntry(child, relPath, out);
    }
  }
}

/** 从 HTML5 拖拽事件提取所有文件与嵌套文件夹（必须同步获取 webkitGetAsEntry）。 */
export async function collectDroppedEntries(dataTransfer: DataTransfer): Promise<TransferEntry[]> {
  const items = dataTransfer.items;
  if (items && items.length > 0) {
    const entries: FsEntry[] = [];
    for (let i = 0; i < items.length; i++) {
      const item = items[i] as DataTransferItem & { webkitGetAsEntry?: () => FsEntry | null };
      if (item.kind !== "file") continue;
      const entry = item.webkitGetAsEntry?.();
      if (entry) entries.push(entry);
    }
    if (entries.length > 0) {
      const out: TransferEntry[] = [];
      for (const entry of entries) {
        await walkEntry(entry, "", out);
      }
      return out;
    }
  }
  return collectInputFiles(dataTransfer.files);
}

function summarizeBatchName(entries: TransferEntry[]): string {
  if (entries.length === 1) {
    return entries[0].path;
  }
  const firstRoot = entries[0].path.split("/")[0];
  if (firstRoot && entries.every((e) => e.path === firstRoot || e.path.startsWith(`${firstRoot}/`))) {
    return `${firstRoot}/ (${entries.length} 项)`;
  }
  return `${entries[0].path} 等 ${entries.length} 项`;
}

export interface SendTransport {
  sendOffer(transferId: number, path: string, size: number, isDir: boolean): Promise<void> | void;
  sendChunk(transferId: number, offset: number, eof: boolean, data: Uint8Array): Promise<void> | void;
  sendCancel(transferId: number): Promise<void> | void;
  getBufferedAmount(): number;
}

interface QueuedTask {
  batchId: number;
  transferId: number;
  entry: TransferEntry;
  cancelled: boolean;
}

interface TransferWaiter {
  accepted: boolean;
  completed: boolean;
  ackedBytes: number;
  error?: string;
  onSignal?: () => void;
}

export class FileSendQueue {
  private nextTransferId: number;
  private nextBatchId = 1;
  private transport: SendTransport;
  private onUpdate: (batches: TransferBatchItem[]) => void;
  private batches: TransferBatchItem[] = [];
  private queue: QueuedTask[] = [];
  private waiters = new Map<number, TransferWaiter>();
  private pumping = false;
  private activeTask: QueuedTask | null = null;
  private closed = false;

  constructor(
    startTransferId: number,
    transport: SendTransport,
    onUpdate: (batches: TransferBatchItem[]) => void,
  ) {
    this.nextTransferId = startTransferId;
    this.transport = transport;
    this.onUpdate = onUpdate;
  }

  enqueue(entries: TransferEntry[]): TransferBatchItem | null {
    if (this.closed || entries.length === 0) return null;
    const batchId = this.nextBatchId++;
    const batch: TransferBatchItem = {
      id: batchId,
      direction: "send",
      name: summarizeBatchName(entries),
      totalFiles: entries.length,
      doneFiles: 0,
      totalBytes: entries.reduce((acc, item) => acc + item.size, 0),
      doneBytes: 0,
      status: "active",
    };
    this.batches.unshift(batch);
    if (this.batches.length > 25) {
      this.batches.length = 25;
    }

    for (const entry of entries) {
      const transferId = this.nextTransferId;
      this.nextTransferId += 2;
      this.queue.push({
        batchId,
        transferId,
        entry,
        cancelled: false,
      });
    }

    this.emitUpdate();
    if (!this.pumping) {
      void this.pump();
    }
    return batch;
  }

  cancelBatch(batchId: number): void {
    const batch = this.batches.find((b) => b.id === batchId);
    if (!batch || batch.status !== "active") return;
    batch.status = "cancelled";
    for (const task of this.queue) {
      if (task.batchId === batchId) {
        task.cancelled = true;
      }
    }
    if (this.activeTask && this.activeTask.batchId === batchId) {
      this.activeTask.cancelled = true;
      const waiter = this.waiters.get(this.activeTask.transferId);
      if (waiter) {
        waiter.error = "已取消传输";
        waiter.onSignal?.();
      }
      void Promise.resolve(this.transport.sendCancel(this.activeTask.transferId)).catch(() => {});
    }
    this.emitUpdate();
  }

  handleSignal(msg: {
    t: string;
    transfer_id?: number;
    received_bytes?: number;
    message?: string;
  }): void {
    const id = Number(msg.transfer_id ?? 0);
    if (!id) return;
    const waiter = this.waiters.get(id);
    if (!waiter) return;

    switch (msg.t) {
      case "file_accept":
        waiter.accepted = true;
        waiter.onSignal?.();
        break;
      case "file_ack":
        waiter.ackedBytes = Math.max(waiter.ackedBytes, Number(msg.received_bytes ?? 0));
        waiter.onSignal?.();
        break;
      case "file_complete":
        waiter.accepted = true;
        waiter.completed = true;
        waiter.onSignal?.();
        break;
      case "file_error":
        waiter.error = String(msg.message ?? "对端接收失败");
        waiter.onSignal?.();
        break;
      case "file_cancel":
        waiter.error = "对端已取消接收";
        waiter.onSignal?.();
        break;
      default:
        break;
    }
  }

  reset(): void {
    this.closed = true;
    for (const batch of this.batches) {
      if (batch.status === "active") {
        batch.status = "cancelled";
      }
    }
    for (const task of this.queue) {
      task.cancelled = true;
    }
    if (this.activeTask) {
      this.activeTask.cancelled = true;
      const waiter = this.waiters.get(this.activeTask.transferId);
      if (waiter) {
        waiter.error = "连接已断开";
        waiter.onSignal?.();
      }
    }
    this.queue = [];
    this.waiters.clear();
    this.emitUpdate();
  }

  getBatches(): TransferBatchItem[] {
    return this.batches;
  }

  private emitUpdate(): void {
    this.onUpdate([...this.batches]);
  }

  private waitForSignal(waiter: TransferWaiter, timeoutMs = 60): Promise<void> {
    return new Promise((resolve) => {
      const timer = window.setTimeout(() => {
        waiter.onSignal = undefined;
        resolve();
      }, timeoutMs);
      waiter.onSignal = () => {
        window.clearTimeout(timer);
        waiter.onSignal = undefined;
        resolve();
      };
    });
  }

  private async pump(): Promise<void> {
    if (this.pumping) return;
    this.pumping = true;
    const batchDoneBytes = new Map<number, number>();

    try {
      while (!this.closed && this.queue.length > 0) {
        const task = this.queue.shift()!;
        const batch = this.batches.find((b) => b.id === task.batchId);
        if (!batch || task.cancelled || batch.status !== "active") {
          continue;
        }

        this.activeTask = task;
        const waiter: TransferWaiter = {
          accepted: false,
          completed: false,
          ackedBytes: 0,
        };
        this.waiters.set(task.transferId, waiter);

        try {
          await this.transport.sendOffer(
            task.transferId,
            task.entry.path,
            task.entry.size,
            task.entry.isDir,
          );

          if (task.entry.isDir || task.entry.size === 0) {
            while (!this.closed && !task.cancelled && !waiter.completed && !waiter.error) {
              await this.waitForSignal(waiter, 200);
            }
            if (waiter.error) throw new Error(waiter.error);
            if (task.cancelled) continue;
          } else {
            while (!this.closed && !task.cancelled && !waiter.accepted && !waiter.completed && !waiter.error) {
              await this.waitForSignal(waiter, 200);
            }
            if (waiter.error) throw new Error(waiter.error);
            if (task.cancelled) continue;

            const file = task.entry.file;
            if (!file) throw new Error("缺少文件内容句柄");
            const committedBefore = batchDoneBytes.get(batch.id) ?? 0;
            let offset = 0;

            while (offset < file.size) {
              if (this.closed || task.cancelled) break;
              if (waiter.error) throw new Error(waiter.error);

              while (
                !this.closed &&
                !task.cancelled &&
                !waiter.error &&
                (offset - waiter.ackedBytes >= MAX_UNACKED_BYTES ||
                  this.transport.getBufferedAmount() > MAX_WS_BUFFERED_BYTES)
              ) {
                await this.waitForSignal(waiter, 25);
              }
              if (this.closed || task.cancelled) break;
              if (waiter.error) throw new Error(waiter.error);

              const end = Math.min(file.size, offset + FILE_CHUNK_SIZE);
              const slice = file.slice(offset, end);
              const data = new Uint8Array(await slice.arrayBuffer());
              const eof = end >= file.size;

              await this.transport.sendChunk(task.transferId, offset, eof, data);
              offset = end;
              batch.doneBytes = Math.min(batch.totalBytes, committedBefore + offset);
              this.emitUpdate();
            }

            if (this.closed || task.cancelled) continue;

            while (!this.closed && !task.cancelled && !waiter.completed && !waiter.error) {
              await this.waitForSignal(waiter, 200);
            }
            if (waiter.error) throw new Error(waiter.error);
            if (task.cancelled) continue;
          }

          const committed = (batchDoneBytes.get(batch.id) ?? 0) + task.entry.size;
          batchDoneBytes.set(batch.id, committed);
          batch.doneFiles += 1;
          batch.doneBytes = Math.min(batch.totalBytes, committed);
          if (batch.doneFiles >= batch.totalFiles && batch.status === "active") {
            batch.status = "done";
          }
          this.emitUpdate();
        } catch (err) {
          if (!task.cancelled && batch.status === "active") {
            batch.status = "error";
            batch.error = err instanceof Error ? err.message : String(err);
            for (const pending of this.queue) {
              if (pending.batchId === batch.id) {
                pending.cancelled = true;
              }
            }
            this.emitUpdate();
          }
        } finally {
          this.waiters.delete(task.transferId);
          this.activeTask = null;
        }
      }
    } finally {
      this.pumping = false;
    }
  }
}
