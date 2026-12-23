import { useEffect, useRef } from "react";
import { createPortal } from "react-dom";
import changelog from "../../CHANGELOG.md?raw";
import { XIcon } from "./icons";
import { ReleaseNotes } from "./ReleaseNotes";

/** 文件开头的大标题和说明不显示,弹窗自己有标题 */
const VERSIONS = changelog.slice(changelog.search(/^## /m));

/** 随程序打包的完整更新日志。样式与关闭方式同 `ConfirmDialog` */
export function ChangelogDialog({ onClose }: { onClose: () => void }) {
  const bodyRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    // 焦点放在正文上,方向键和翻页键才能滚动
    bodyRef.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  return createPortal(
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-background/60 p-4 backdrop-blur-sm animate-fade-soft"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="otr-changelog-title"
        data-theme-part="card"
        className="flex max-h-[80vh] w-full max-w-2xl flex-col overflow-hidden rounded-xl border border-border bg-card shadow-lg animate-pop-in"
      >
        <div className="flex shrink-0 items-center justify-between border-b border-border/40 py-3 pl-5 pr-3">
          <h3 id="otr-changelog-title" className="text-sm font-semibold text-foreground">
            更新日志
          </h3>
          <button
            type="button"
            onClick={onClose}
            aria-label="关闭"
            data-theme-part="button"
            className="flex h-7 w-7 items-center justify-center rounded-lg text-muted-foreground transition-colors hover:bg-overlay/5 hover:text-foreground"
          >
            <XIcon className="h-4 w-4" />
          </button>
        </div>
        <div
          ref={bodyRef}
          tabIndex={-1}
          className="scroll-thin min-h-0 overflow-y-auto px-5 py-4 outline-none"
        >
          <ReleaseNotes text={VERSIONS} />
        </div>
      </div>
    </div>,
    document.body,
  );
}
