import { memo, type ReactNode } from "react";

/** `**粗体**` 和 `` `代码` ``,别的写法原样显示 */
function inline(text: string): ReactNode[] {
  return text.split(/(\*\*.+?\*\*|`[^`]+`)/).map((part, i) => {
    if (part.length > 4 && part.startsWith("**") && part.endsWith("**")) {
      return (
        <strong key={i} className="font-semibold text-foreground">
          {inline(part.slice(2, -2))}
        </strong>
      );
    }
    if (part.length > 2 && part.startsWith("`") && part.endsWith("`")) {
      return (
        <code key={i} className="rounded bg-muted px-1 py-0.5 font-mono text-11px">
          {part.slice(1, -1)}
        </code>
      );
    }
    return part;
  });
}

/**
 * 更新说明,只认标题、列表、粗体和行内代码。
 * 正文来自网上的 Release,所以只拼 React 节点,不生成 HTML。
 */
export const ReleaseNotes = memo(function ReleaseNotes({ text }: { text: string }) {
  const blocks: ReactNode[] = [];
  let items: ReactNode[] = [];
  const endList = () => {
    if (items.length === 0) return;
    blocks.push(
      <ul key={blocks.length} className="list-disc space-y-1 pl-4 marker:text-muted-foreground/60">
        {items}
      </ul>,
    );
    items = [];
  };
  for (const raw of text.split("\n")) {
    const line = raw.trim();
    const item = /^[-*]\s+(.+)$/.exec(line);
    if (item) {
      items.push(<li key={items.length}>{inline(item[1])}</li>);
      continue;
    }
    endList();
    const heading = /^(#{1,6})\s+(.+)$/.exec(line);
    if (heading) {
      const major = heading[1].length <= 2;
      blocks.push(
        major ? (
          <h4 key={blocks.length} className="pt-4 text-sm font-semibold text-foreground first:pt-0">
            {inline(heading[2])}
          </h4>
        ) : (
          <h5 key={blocks.length} className="pt-1 font-semibold text-foreground first:pt-0">
            {inline(heading[2])}
          </h5>
        ),
      );
    } else if (line) {
      blocks.push(<p key={blocks.length}>{inline(line)}</p>);
    }
  }
  endList();
  return (
    <div className="select-text space-y-2 break-words text-xs leading-relaxed text-muted-foreground">
      {blocks}
    </div>
  );
});
