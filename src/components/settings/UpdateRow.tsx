import { useCallback, useState } from "react";
import { api } from "../../api/bindings";
import type { UpdateHook } from "../../hooks/useUpdate";
import { ChangelogDialog } from "../ChangelogDialog";
import { ChevronDownIcon, RefreshIcon } from "../icons";
import { ReleaseNotes } from "../ReleaseNotes";

const MB = 1024 * 1024;

const LINK =
  "px-1 text-xs font-medium text-muted-foreground transition-colors hover:text-foreground hover:underline";

/** 新版本的说明,默认展开 */
function NewVersionNotes({ version, notes }: { version: string; notes: string }) {
  const [open, setOpen] = useState(true);
  // 正文第一行是「## OTR vX.Y.Z」,和这里的标题重复
  const [first, ...rest] = notes.split("\n");
  const text = first.startsWith("#") && first.includes(version) ? rest.join("\n") : notes;
  return (
    <div className="mt-3 overflow-hidden rounded-lg border border-border/60 bg-background">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
        className="flex w-full items-center justify-between gap-3 px-3 py-2 text-left text-xs font-semibold transition-colors hover:bg-overlay/5"
      >
        v{version} 更新说明
        <ChevronDownIcon
          className={`h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform ${
            open ? "" : "-rotate-90"
          }`}
        />
      </button>
      {open ? (
        <div className="scroll-thin max-h-56 overflow-y-auto border-t border-border/40 px-3 py-2.5">
          <ReleaseNotes text={text} />
        </div>
      ) : null}
    </div>
  );
}

/** 「版本与缓存」的第一行:当前版本、检测更新、更新进度、更新说明 */
export function UpdateRow({
  appVersion,
  update,
}: {
  appVersion: string;
  update: UpdateHook;
}) {
  const { info, checking, progress, error } = update;
  const [checked, setChecked] = useState(false);
  const [openErr, setOpenErr] = useState<string | null>(null);
  const [showLog, setShowLog] = useState(false);
  const closeLog = useCallback(() => setShowLog(false), []);
  const available = info?.hasUpdate ? info : null;
  const downloading = progress?.stage === "downloading" ? progress : null;
  const percent = downloading?.total
    ? Math.floor((downloading.downloaded / downloading.total) * 100)
    : 0;
  const message = error ?? openErr;

  const openReleases = () => {
    setOpenErr(null);
    api.openReleases().catch((err) => setOpenErr(String(err)));
  };

  return (
    <div className="border-b border-border/40 px-4 py-3">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0 flex-1 basis-48">
          <div className="text-sm font-medium">
            当前版本 {appVersion}
            {available ? (
              <span
                data-theme-part="badge"
                className="ml-2 rounded-md bg-notice/15 px-1.5 py-0.5 text-xs font-medium text-notice"
              >
                可更新到 v{available.latestVersion}
              </span>
            ) : null}
          </div>
          {message ? (
            <div role="alert" className="mt-1 break-words text-xs text-destructive">
              {message}
            </div>
          ) : checked && !checking && info && !available ? (
            <div className="mt-1 text-xs text-muted-foreground">已是最新版本</div>
          ) : null}
        </div>
        <div className="flex shrink-0 items-center gap-2">
          <button type="button" onClick={() => setShowLog(true)} className={LINK}>
            更新日志
          </button>
          {progress ? null : (
            <>
              {available?.canInstall || (error && !available) ? (
                <button type="button" onClick={openReleases} className={LINK}>
                  前往 Releases
                </button>
              ) : null}
              <button
                type="button"
                onClick={() => {
                  setChecked(true);
                  setOpenErr(null);
                  void update.check();
                }}
                disabled={checking}
                data-theme-part="button"
                className="inline-flex h-8 items-center gap-1.5 rounded-lg border border-border bg-background px-3 text-xs font-medium transition-colors hover:bg-overlay/5 disabled:opacity-50"
              >
                <RefreshIcon className={`h-3.5 w-3.5 ${checking ? "animate-spin" : ""}`} />
                检测更新
              </button>
            </>
          )}
          {available || progress ? (
            <button
              type="button"
              onClick={available?.canInstall ? () => void update.install() : openReleases}
              disabled={checking || progress !== null}
              data-theme-part="button"
              className="inline-flex h-8 items-center rounded-lg bg-primary px-3 text-xs font-medium tabular-nums text-primary-foreground transition-colors hover:bg-primary/90 disabled:opacity-60"
            >
              {downloading
                ? `下载中 ${percent}%`
                : progress
                  ? "准备重启…"
                  : !available?.canInstall
                    ? "前往 Releases"
                    : error
                      ? "重试更新"
                      : "立即更新"}
            </button>
          ) : null}
        </div>
      </div>
      {progress ? (
        <div className="mt-3 animate-fade-in">
          <div
            role="progressbar"
            aria-label="更新进度"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={downloading ? percent : 100}
            data-theme-part="progress"
            className="h-1.5 overflow-hidden rounded-full bg-muted/60"
          >
            <div
              data-theme-part="progress-fill"
              className="h-full rounded-full bg-primary transition-[width] duration-200"
              style={{ width: `${downloading ? percent : 100}%` }}
            />
          </div>
          {downloading?.total ? (
            <div className="mt-1 text-right text-11px tabular-nums text-muted-foreground">
              {(downloading.downloaded / MB).toFixed(1)} / {(downloading.total / MB).toFixed(1)} MB
            </div>
          ) : null}
        </div>
      ) : null}
      {available?.notes ? (
        <NewVersionNotes version={available.latestVersion} notes={available.notes} />
      ) : null}
      {showLog ? <ChangelogDialog onClose={closeLog} /> : null}
    </div>
  );
}
