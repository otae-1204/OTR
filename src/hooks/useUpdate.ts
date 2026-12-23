import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api, type UpdateInfo, type UpdateProgress } from "../api/bindings";

export interface UpdateHook {
  /** 最近一次查到的结果,还没查到过为 null */
  info: UpdateInfo | null;
  checking: boolean;
  /** 正在更新时的进度,没在更新为 null */
  progress: UpdateProgress | null;
  error: string | null;
  check: () => Promise<void>;
  install: () => Promise<void>;
}

/** 放在 App 一层:更新途中切去别的页面再回来,进度还在 */
export function useUpdate(): UpdateHook {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [checking, setChecking] = useState(false);
  const [progress, setProgress] = useState<UpdateProgress | null>(null);
  const [error, setError] = useState<string | null>(null);

  // 启动时查一次,连不上就算了,等用户自己点
  useEffect(() => {
    api
      .checkUpdate()
      .then((next) => {
        setInfo(next);
        setError(next.lastError);
      })
      .catch((err) => console.error("[useUpdate] 检测更新失败", err));
  }, []);

  const check = useCallback(async () => {
    setChecking(true);
    setError(null);
    try {
      setInfo(await api.checkUpdate());
    } catch (err) {
      setError(String(err));
    } finally {
      setChecking(false);
    }
  }, []);

  const install = useCallback(async () => {
    setError(null);
    setProgress({ stage: "downloading", downloaded: 0, total: 0 });
    let unlisten: (() => void) | undefined;
    try {
      unlisten = await listen<UpdateProgress>("update://progress", (e) =>
        setProgress(e.payload),
      );
      // 成功后程序马上重启,停在「准备重启」就行
      await api.installUpdate();
    } catch (err) {
      setError(String(err));
      setProgress(null);
    } finally {
      unlisten?.();
    }
  }, []);

  return { info, checking, progress, error, check, install };
}
