import { useEffect, useState } from "react";
import { todayStr } from "../lib/range";

/**
 * 今天的本地日期,跨过零点后自动更新。日期没变时 React 会跳过这次更新,不会重渲染。
 * 用轮询而不是定时到零点:电脑睡眠时定时器会停,醒来后对不上。
 */
export function useToday(): string {
  const [today, setToday] = useState(todayStr);
  useEffect(() => {
    const timer = window.setInterval(() => setToday(todayStr()), 30_000);
    return () => window.clearInterval(timer);
  }, []);
  return today;
}
