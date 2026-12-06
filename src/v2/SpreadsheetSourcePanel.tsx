import { type FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { Download, FileSpreadsheet } from "lucide-react";

interface TraceRow {
  sheet: string;
  cell: string;
  sn: string;
  supplier: string;
  status: string;
  color: string;
}

interface SpreadsheetTrace {
  source_sha256: string;
  unique_sn_count: number;
  rows: TraceRow[];
}

interface Props {
  mode: "offline" | "network";
  onBusyChange: (busy: boolean) => void;
}

const pageSize = 100;

function SupplierMark({ color, name }: { color: string; name: string }) {
  return <span className="v2-source-supplier"><i aria-hidden="true" style={{ backgroundColor: color }} />{name}</span>;
}

export default function SpreadsheetSourcePanel({ mode, onBusyChange }: Props) {
  const prefix = mode === "network" ? "v2_network" : "v2";
  const [sourcePath, setSourcePath] = useState("");
  const [trace, setTrace] = useState<SpreadsheetTrace | null>(null);
  const [page, setPage] = useState(0);
  const [annotateOriginal, setAnnotateOriginal] = useState(false);
  const [password, setPassword] = useState("");
  const [notice, setNotice] = useState<{ type: "error" | "success"; text: string } | null>(null);
  const [busy, setBusy] = useState<"scan" | "export" | null>(null);
  const running = useRef(false);
  const mounted = useRef(true);
  const fileName = sourcePath.split(/[\\/]/).pop() ?? "";
  const pageCount = Math.ceil((trace?.rows.length ?? 0) / pageSize);
  const legend = useMemo(() => {
    const entries = new Map<string, Pick<TraceRow, "supplier" | "color">>();
    for (const { supplier, color } of trace?.rows ?? []) {
      entries.set(`${color}:${supplier}`, { supplier, color });
    }
    return [...entries.values()];
  }, [trace]);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      onBusyChange(false);
    };
  }, [onBusyChange]);

  function begin(action: "scan" | "export") {
    if (running.current) return false;
    running.current = true;
    setBusy(action);
    onBusyChange(true);
    return true;
  }

  function end() {
    if (!mounted.current) return;
    running.current = false;
    setBusy(null);
    onBusyChange(false);
  }

  async function selectWorkbook() {
    if (!begin("scan")) return;
    setPassword("");
    try {
      const selected = await open({
        title: "选择 SN 来源表格", directory: false, multiple: false,
        filters: [{ name: "Excel 工作簿", extensions: ["xlsx", "xls"] }],
      });
      if (typeof selected !== "string" || !mounted.current) return;
      setSourcePath(selected);
      setTrace(null);
      setPage(0);
      setAnnotateOriginal(/\.xlsx$/i.test(selected));
      setNotice(null);
      const result = await invoke<SpreadsheetTrace>(`${prefix}_trace_spreadsheet`, { sourcePath: selected });
      if (mounted.current) setTrace(result);
    } catch (error) {
      if (mounted.current) setNotice({ type: "error", text: `表格寻源失败：${error instanceof Error ? error.message : String(error)}` });
    } finally {
      end();
    }
  }

  async function exportWorkbook(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!trace?.rows.length || !password || !begin("export")) return;
    setPassword("");
    setNotice(null);
    try {
      const path = await save({
        title: annotateOriginal ? "导出原表标色副本" : "导出彩色匹配清单",
        defaultPath: fileName.replace(/\.xlsx?$/i, "") + (annotateOriginal ? "-标色副本.xlsx" : "-SN寻源.xlsx"),
        filters: [{ name: "Excel 工作簿", extensions: ["xlsx"] }],
      });
      if (!path || !mounted.current) return;
      if (path === sourcePath) throw new Error("请选择新文件名，以保留原始表格。");
      await invoke(`${prefix}_export_spreadsheet_trace`, { sourcePath, sourceSha256: trace.source_sha256, path, password, annotateOriginal });
      if (mounted.current) setNotice({ type: "success", text: `已导出：${path}` });
    } catch (error) {
      if (mounted.current) setNotice({ type: "error", text: `导出失败：${error instanceof Error ? error.message : String(error)}` });
    } finally {
      end();
    }
  }

  return (
    <section className="v2-page v2-source-page" aria-labelledby="v2-source-title">
      <header className="v2-page-heading">
        <div><span className="v2-eyebrow">库存与数据</span><h2 id="v2-source-title">表格 SN 寻源</h2>
          <p>选择 .xls 或 .xlsx 文件，按库存 SN 查找供应商。长数字或带前导零的 SN 请在 Excel 中存为文本。</p>
          {mode === "network" && <p>工作簿在本机读取，候选单元格值将发送至当前库存服务器。</p>}</div>
        <button className="v2-button primary" type="button" onClick={() => void selectWorkbook()} disabled={busy !== null}>
          <FileSpreadsheet size={16} />{busy === "scan" ? "正在读取…" : sourcePath ? "重新选择表格" : "选择表格"}
        </button>
      </header>
      {notice && <div className={`v2-notice ${notice.type}`} role="status">{notice.text}</div>}
      {sourcePath && <section className="v2-panel v2-source-results" aria-labelledby="v2-source-file">
        <div className="v2-source-heading"><h3 id="v2-source-file">{fileName}</h3>
          {trace && <span>{trace.unique_sn_count} 个 SN · {trace.rows.length} 条匹配记录</span>}</div>
        {trace && (trace.rows.length === 0
          ? <p className="v2-muted-value">此表格中没有匹配到库存 SN。</p>
          : <>
            <ul className="v2-source-legend" aria-label="供应商颜色图例">
              {legend.map(({ supplier, color }) => <li key={`${color}:${supplier}`}><SupplierMark color={color} name={supplier} /></li>)}
            </ul>
            <form className="v2-source-export" onSubmit={(event) => void exportWorkbook(event)}>
              <label><span>导出内容</span><select value={annotateOriginal ? "copy" : "report"} disabled={busy !== null}
                onChange={(event) => { setAnnotateOriginal(event.target.value === "copy"); setPassword(""); }}>
                {/\.xlsx$/i.test(fileName) && <option value="copy">原表标色副本</option>}
                <option value="report">彩色匹配清单</option>
              </select></label>
              <label><span>{mode === "network" ? "当前账号密码" : "危险操作密码"}</span>
                <input type="password" value={password} onChange={(event) => setPassword(event.target.value)}
                  autoComplete="off" required disabled={busy !== null} /></label>
              <button className="v2-button" type="submit" disabled={!password || busy !== null}><Download size={16} />{busy === "export" ? "正在导出…" : "导出 Excel"}</button>
              {/\.xls$/i.test(fileName) && <small>如需在原表上标色，请先将 .xls 另存为 .xlsx 后重新选择。</small>}
              {annotateOriginal && <small>标色副本保留原表结构，同一单元格含不同供应商时用琥珀色标记。</small>}
            </form>
            <div className="v2-table-wrap v2-source-table"><table>
              <thead><tr><th>工作表</th><th>单元格</th><th>SN</th><th>供应商</th></tr></thead>
              <tbody>{trace.rows.slice(page * pageSize, (page + 1) * pageSize).map((row, index) =>
                <tr key={page * pageSize + index}><td>{row.sheet}</td><td className="v2-mono">{row.cell}</td>
                  <td className="v2-mono"><span className="v2-source-sn" style={{ backgroundColor: row.color }}>{row.sn}</span></td>
                  <td title={row.status === "ambiguous" ? "同一 SN 对应多个可能的来源" : undefined}><SupplierMark color={row.color} name={row.supplier} /></td></tr>)}</tbody>
            </table></div>
            {pageCount > 1 && <nav className="v2-source-pagination" aria-label="结果分页">
              <button className="v2-button" type="button" disabled={!page} onClick={() => setPage(page - 1)}>上一页</button>
              <span>第 {page + 1} / {pageCount} 页</span>
              <button className="v2-button" type="button" disabled={page + 1 >= pageCount} onClick={() => setPage(page + 1)}>下一页</button>
            </nav>}
          </>)}
      </section>}
    </section>
  );
}
