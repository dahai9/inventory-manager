//! Read potential SNs with their original coordinates and write a separate match report.
use calamine::{open_workbook, DataType, Reader, SheetType, Xls, Xlsx};
use rust_xlsxwriter::{row_col_to_cell, Color, Format, Workbook, XlsxError};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_UNIQUE_TOKENS: usize = 50_000;
const MAX_OCCURRENCES: usize = 100_000;
const MAX_TOKEN_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpreadsheetSnCell {
    pub sheet: String,
    pub cell: String,
    pub token: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SpreadsheetTraceRow {
    pub sheet: String,
    pub cell: String,
    pub sn: String,
    pub supplier: String,
    pub status: String,
    pub color: String,
}

#[derive(Default)]
struct CandidateCells {
    cells: Vec<SpreadsheetSnCell>,
    unique: HashSet<String>,
    token_bytes: usize,
}

impl CandidateCells {
    fn add<T: DataType>(
        &mut self,
        sheet: &str,
        row: u32,
        col: u32,
        value: &T,
    ) -> Result<(), String> {
        let raw: Cow<'_, str> = if let Some(s) = value.get_string() {
            Cow::Borrowed(s)
        } else if let Some(n) = value.get_int() {
            Cow::Owned(n.to_string())
        } else if let Some(n) = value.get_float().filter(|v| v.is_finite()) {
            Cow::Owned(n.to_string())
        } else {
            return Ok(());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let col = u16::try_from(col).map_err(|_| "工作表列坐标超出范围")?;
        let address = row_col_to_cell(row, col);
        let mut in_cell = HashSet::new();
        // Try the entire value first so SNs containing spaces or punctuation remain matchable.
        // Tokens are also matched as whole values, never as arbitrary substrings.
        let parts = trimmed
            .split(|ch: char| {
                ch.is_whitespace() || matches!(ch, ',' | '，' | ';' | '；' | '、' | '|')
            })
            .flat_map(|part| {
                let labeled = part.split([':', '：', '[', ']', '【', '】', '(', ')', '（', '）']);
                std::iter::once(part).chain(labeled)
            });
        for token in std::iter::once(trimmed)
            .chain(parts)
            .filter(|s| !s.is_empty())
        {
            let token = token.to_uppercase();
            if !in_cell.insert(token.clone()) {
                continue;
            }
            self.unique.insert(token.clone());
            self.token_bytes += token.len();
            if self.unique.len() > MAX_UNIQUE_TOKENS
                || self.cells.len() == MAX_OCCURRENCES
                || self.token_bytes > MAX_TOKEN_BYTES
            {
                return Err("表格内容过多，请拆分文件后重试（最多 5 万个不同候选值、10 万处候选记录、64 MiB 候选文本）".into());
            }
            self.cells.push(SpreadsheetSnCell {
                sheet: sheet.into(),
                cell: address.clone(),
                token,
            });
        }
        Ok(())
    }
}

pub fn read_trace_spreadsheet(path: &Path) -> Result<Vec<SpreadsheetSnCell>, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("无法读取表格：{e}"))?
        .len();
    if size > MAX_FILE_BYTES {
        return Err("表格超过 64 MiB，请拆分文件后重试".into());
    }
    let mut candidates = CandidateCells::default();
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("xlsx") => {
            let file = std::fs::File::open(path).map_err(|e| format!("无法读取表格：{e}"))?;
            let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))
                .map_err(|e| format!("无法打开 XLSX 文件：{e}"))?;
            if archive.len() > 10_000 {
                return Err("工作簿包含超过 1 万个内部文件，请拆分后重试".into());
            }
            let mut expanded_bytes = 0u64;
            for index in 0..archive.len() {
                expanded_bytes = expanded_bytes.saturating_add(
                    archive
                        .by_index_raw(index)
                        .map_err(|e| format!("无法读取 XLSX 内容：{e}"))?
                        .size(),
                );
                if expanded_bytes > 256 * 1024 * 1024 {
                    return Err("工作簿解压后超过 256 MiB，请拆分文件后重试".into());
                }
            }
            let mut workbook =
                Xlsx::new(archive.into_inner()).map_err(|e| format!("无法打开 XLSX 文件：{e}"))?;
            let sheets: Vec<_> = workbook
                .sheets_metadata()
                .iter()
                .filter(|s| s.typ == SheetType::WorkSheet)
                .map(|s| s.name.clone())
                .collect();
            for name in sheets {
                // Streaming avoids materializing the empty rectangle between far-apart cells.
                let mut cells = workbook
                    .worksheet_cells_reader(&name)
                    .map_err(|e| format!("无法读取工作表 {name}：{e}"))?;
                while let Some(cell) = cells
                    .next_cell()
                    .map_err(|e| format!("无法读取工作表 {name}：{e}"))?
                {
                    let (row, col) = cell.get_position();
                    candidates.add(&name, row, col, cell.get_value())?;
                }
            }
        }
        Some("xls") => {
            let mut workbook: Xls<_> =
                open_workbook(path).map_err(|e| format!("无法打开 XLS 文件：{e}"))?;
            let sheets: Vec<_> = workbook
                .sheets_metadata()
                .iter()
                .filter(|s| s.typ == SheetType::WorkSheet)
                .map(|s| s.name.clone())
                .collect();
            for name in sheets {
                let range = workbook
                    .worksheet_range(&name)
                    .map_err(|e| format!("无法读取工作表 {name}：{e}"))?;
                let (top, left) = range.start().unwrap_or_default();
                for (row, col, val) in range.used_cells() {
                    candidates.add(&name, top + row as u32, left + col as u32, val)?;
                }
            }
        }
        _ => return Err("请选择 .xlsx 或 .xls 格式的 Excel 工作簿".into()),
    }
    Ok(candidates.cells)
}

fn xlsx_error(error: XlsxError) -> String {
    format!("生成寻源结果表失败：{error}")
}

pub fn write_trace_workbook(path: &Path, rows: &[SpreadsheetTraceRow]) -> Result<(), String> {
    if rows.len() > MAX_OCCURRENCES {
        return Err("寻源结果超过 10 万条记录".into());
    }
    let mut workbook = Workbook::new();
    let mut colors = HashMap::new();
    let mut legend = BTreeMap::new();
    let header = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0x235347))
        .set_font_color(Color::White);
    let sheet = workbook.add_worksheet();
    sheet.set_name("表格 SN 寻源").map_err(xlsx_error)?;
    sheet
        .write_row_with_format(
            0,
            0,
            ["来源工作表", "单元格", "SN", "供应商", "匹配结果"],
            &header,
        )
        .map_err(xlsx_error)?;
    for (col, width) in [26, 12, 32, 40, 22].into_iter().enumerate() {
        sheet
            .set_column_width(col as u16, width)
            .map_err(xlsx_error)?;
    }
    sheet.set_freeze_panes(1, 0).map_err(xlsx_error)?;
    for (i, entry) in rows.iter().enumerate() {
        let status = match entry.status.as_str() {
            "matched" => "已匹配",
            "missing_supplier" => "未记录供应商",
            "ambiguous" => "供应商待确认",
            value => return Err(format!("未知寻源状态：{value}")),
        };
        let fill = if let Some(format) = colors.get(entry.color.as_str()) {
            format
        } else {
            let rgb = entry
                .color
                .strip_prefix('#')
                .filter(|hex| hex.len() == 6)
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .ok_or("无效的供应商标注颜色")?;
            colors
                .entry(entry.color.as_str())
                .or_insert_with(|| Format::new().set_background_color(Color::RGB(rgb)))
        };
        let row = i as u32 + 1;
        sheet
            .write_row(row, 0, [entry.sheet.as_str(), entry.cell.as_str()])
            .map_err(xlsx_error)?;
        sheet
            .write_row_with_format(row, 2, [entry.sn.as_str(), entry.supplier.as_str()], fill)
            .map_err(xlsx_error)?;
        sheet.write_string(row, 4, status).map_err(xlsx_error)?;
        *legend
            .entry((entry.supplier.as_str(), status, entry.color.as_str()))
            .or_insert(0u32) += 1;
    }
    if !rows.is_empty() {
        sheet
            .autofilter(0, 0, rows.len() as u32, 4)
            .map_err(xlsx_error)?;
    }
    let key = workbook.add_worksheet();
    key.set_name("颜色图例").map_err(xlsx_error)?;
    key.write_row_with_format(0, 0, ["供应商", "匹配结果", "出现次数"], &header)
        .map_err(xlsx_error)?;
    for (col, width) in [40, 22, 14].into_iter().enumerate() {
        key.set_column_width(col as u16, width)
            .map_err(xlsx_error)?;
    }
    for (i, ((supplier, status, color), count)) in legend.into_iter().enumerate() {
        let row = i as u32 + 1;
        key.write_row_with_format(row, 0, [supplier, status], &colors[color])
            .map_err(xlsx_error)?;
        key.write_number(row, 2, count).map_err(xlsx_error)?;
    }
    workbook.save(path).map_err(xlsx_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::Data;
    use uuid::Uuid;

    #[test]
    fn scans_sparse_and_hidden_worksheets_with_original_coordinates_and_whole_tokens() {
        let path = std::env::temp_dir().join(format!("trace-input-{}.xlsx", Uuid::now_v7()));
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name("收货记录").unwrap();
        sheet.write_string(6, 3, " sn-1，SN-2；sn-1 ").unwrap();
        sheet.write_string(8, 26, "00123").unwrap();
        sheet.write_number(9, 25, 123).unwrap();
        let hidden = workbook.add_worksheet();
        hidden.set_name("历史库存").unwrap().set_hidden(true);
        hidden.write_string(65_535, 511, "sn-1").unwrap();
        workbook.save(&path).unwrap();

        let cells = read_trace_spreadsheet(&path).unwrap();
        let actual: Vec<_> = cells
            .iter()
            .map(|c| (c.sheet.as_str(), c.cell.as_str(), c.token.as_str()))
            .collect();
        assert_eq!(
            actual,
            [
                ("收货记录", "D7", "SN-1，SN-2；SN-1"),
                ("收货记录", "D7", "SN-1"),
                ("收货记录", "D7", "SN-2"),
                ("收货记录", "AA9", "00123"),
                ("收货记录", "Z10", "123"),
                ("历史库存", "SR65536", "SN-1"),
            ]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn includes_whole_values_and_codes_in_inline_labels_and_brackets() {
        let mut cells = CandidateCells::default();
        cells
            .add(
                "来源",
                0,
                0,
                &Data::String("SN：abc-001、到货【sku-02】 (SN:ABC-003)".into()),
            )
            .unwrap();
        let tokens: Vec<_> = cells.cells.iter().map(|c| c.token.as_str()).collect();
        for expected in [
            "SN：ABC-001、到货【SKU-02】 (SN:ABC-003)",
            "SN：ABC-001",
            "ABC-001",
            "SKU-02",
            "ABC-003",
        ] {
            assert!(tokens.contains(&expected));
        }
        assert!(!tokens.contains(&"ABC"));
    }

    #[test]
    fn oversized_text_is_rejected_and_non_sn_data_types_are_skipped() {
        let mut candidates = CandidateCells::default();
        candidates.add("测试", 0, 0, &Data::Bool(true)).unwrap();
        candidates.add("测试", 0, 1, &Data::Empty).unwrap();
        assert!(candidates.cells.is_empty());
        candidates.token_bytes = MAX_TOKEN_BYTES;
        let error = candidates
            .add("测试", 1, 2, &Data::String("SN-100".into()))
            .unwrap_err();
        assert!(error.contains("拆分文件"));
    }

    #[test]
    fn result_workbook_preserves_text_and_groups_occurrences_in_the_legend() {
        let path = std::env::temp_dir().join(format!("trace-output-{}.xlsx", Uuid::now_v7()));
        let rows: Vec<_> = [
            ("A1", "00123", "星澜", "matched", "#D6EFFA"),
            ("A2", "4-6", "星澜", "matched", "#D6EFFA"),
            ("B2", "=DEMO", "南桥、星澜", "ambiguous", "#FFF0DD"),
            ("C2", "SN-5", "", "missing_supplier", "#DEDFE0"),
        ]
        .into_iter()
        .map(|(cell, sn, supplier, status, color)| SpreadsheetTraceRow {
            sheet: "来货表".into(),
            cell: cell.into(),
            sn: sn.into(),
            supplier: supplier.into(),
            status: status.into(),
            color: color.into(),
        })
        .collect();
        write_trace_workbook(&path, &rows).unwrap();
        let mut workbook: Xlsx<_> = open_workbook(&path).unwrap();
        assert_eq!(workbook.sheet_names(), ["表格 SN 寻源", "颜色图例"]);
        let detail = workbook.worksheet_range("表格 SN 寻源").unwrap();
        assert_eq!(
            detail.get_value((1, 2)).unwrap().get_string(),
            Some("00123")
        );
        assert_eq!(
            detail.get_value((3, 2)).unwrap().get_string(),
            Some("=DEMO")
        );
        assert_eq!(
            detail.get_value((3, 4)).unwrap().get_string(),
            Some("供应商待确认")
        );
        assert_eq!(
            detail.get_value((4, 4)).unwrap().get_string(),
            Some("未记录供应商")
        );
        let legend = workbook.worksheet_range("颜色图例").unwrap();
        let row = legend
            .rows()
            .find(|r| r[0].get_string() == Some("星澜"))
            .unwrap();
        assert_eq!(row[2].as_i64(), Some(2));
        // Calamine reads values only. Inspect the saved Excel fills as well.
        use std::io::Read;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut styles = String::new();
        archive
            .by_name("xl/styles.xml")
            .unwrap()
            .read_to_string(&mut styles)
            .unwrap();
        for fill in ["FFD6EFFA", "FFFFF0DD", "FFDEDFE0"] {
            assert!(styles.contains(fill));
        }
        drop(archive);
        drop(workbook);
        std::fs::remove_file(path).unwrap();
    }
}
