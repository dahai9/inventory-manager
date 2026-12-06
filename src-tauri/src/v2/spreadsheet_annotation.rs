//! Patch only the OOXML parts needed to overlay supplier colors and append a legend.
use super::spreadsheet_trace::SpreadsheetTraceRow;
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Read, Write};
use std::ops::Range;
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

const SS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const WORKBOOK: &str = "xl/workbook.xml";
const BOOK_RELS: &str = "xl/_rels/workbook.xml.rels";
const TYPES: &str = "[Content_Types].xml";
const MIXED: &str = "#FBBF24";
const MAX_XML: u64 = 64 * 1024 * 1024;
const MAX_TOTAL: u64 = 256 * 1024 * 1024;

type Cells = BTreeMap<String, String>;
type Edit = (Range<usize>, String);

fn parse(xml: &str) -> Result<Document<'_>, String> {
    Document::parse_with_options(
        xml,
        ParsingOptions {
            nodes_limit: 1_500_000,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn read_xml(archive: &mut ZipArchive<File>, name: &str) -> Result<String, String> {
    let entry = archive.by_name(name).map_err(|e| format!("{name}：{e}"))?;
    if entry.size() > MAX_XML {
        return Err(format!("{name} 超过 XML 大小限制"));
    }
    let mut text = String::new();
    entry
        .take(MAX_XML + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_XML {
        return Err(format!("{name} 超过 XML 大小限制"));
    }
    Ok(text)
}

fn apply(xml: &str, mut edits: Vec<Edit>) -> Result<String, String> {
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;
    for (range, fragment) in edits {
        out.push_str(xml.get(pos..range.start).ok_or("工作簿 XML 结构重叠")?);
        out.push_str(&fragment);
        pos = range.end;
    }
    out.push_str(&xml[pos..]);
    Ok(out)
}

fn append_child(xml: &str, node: Node<'_, '_>, addition: String) -> Result<Edit, String> {
    let range = node.range();
    let el = &xml[range.clone()];
    if el.ends_with("/>") {
        let qname = el[1..]
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .ok_or("无效 XML 元素")?;
        return Ok((range.end - 2..range.end, format!(">{addition}</{qname}>")));
    }
    let offset = range.start + el.rfind("</").ok_or("XML 元素缺少结束标记")?;
    Ok((offset..offset, addition))
}

// Inserting explicit namespaces also supports source documents using namespace prefixes.
fn relationship_target(target: &str) -> Result<String, String> {
    let mut parts = if target.starts_with('/') {
        vec![]
    } else {
        vec!["xl"]
    };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or("工作簿关系路径无效")?;
            }
            value if !value.contains(['\\', ':', '?', '#']) => parts.push(value),
            _ => return Err("不支持的工作簿关系路径".into()),
        }
    }
    Ok(parts.join("/"))
}

fn cell_number(s: &str) -> Option<(u32, u32)> {
    let split = s.bytes().position(|b| !b.is_ascii_uppercase())?;
    if split == 0 || split > 3 || s[split..].starts_with('0') {
        return None;
    }
    let col = s[..split]
        .bytes()
        .fold(0, |sum, b| sum * 26 + u32::from(b - b'A' + 1));
    let row: u32 = s[split..].parse().ok()?;
    (col <= 16_384 && (1..=1_048_576).contains(&row)).then_some((row, col))
}

fn valid_color(color: &str) -> bool {
    color
        .strip_prefix('#')
        .is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn add_differential_formats(
    styles: &str,
    palette: &mut BTreeMap<String, usize>,
) -> Result<String, String> {
    let doc = parse(styles)?;
    let root = doc.root_element();
    if !root.has_tag_name((SS, "styleSheet")) {
        return Err("不支持的工作簿样式格式".into());
    }
    let dxfs = root.children().find(|n| n.has_tag_name((SS, "dxfs")));
    let existing = dxfs
        .map(|n| n.children().filter(|c| c.has_tag_name((SS, "dxf"))).count())
        .unwrap_or(0);
    if existing + palette.len() > 65_490 {
        return Err("工作簿条件格式数量超过 Excel 限制".into());
    }
    let mut formats = String::new();
    for (i, (color, id)) in palette.iter_mut().enumerate() {
        *id = existing + i;
        write!(formats, r#"<dxf xmlns="{SS}"><fill><patternFill><bgColor rgb="FF{}"/></patternFill></fill></dxf>"#, &color[1..]).unwrap();
    }
    let count = (existing + palette.len()).to_string();
    let mut edits = Vec::new();
    if let Some(node) = dxfs {
        if let Some(attr) = node.attribute_node("count") {
            edits.push((attr.range_value(), count));
        }
        edits.push(append_child(styles, node, formats)?);
    } else {
        let addition = format!(r#"<dxfs xmlns="{SS}" count="{count}">{formats}</dxfs>"#);
        if let Some(next) = root.children().find(|n| {
            n.is_element() && matches!(n.tag_name().name(), "tableStyles" | "colors" | "extLst")
        }) {
            let pos = next.range().start;
            edits.push((pos..pos, addition));
        } else {
            edits.push(append_child(styles, root, addition)?);
        }
    }
    apply(styles, edits)
}

fn annotate_sheet(
    xml: &str,
    cells: &Cells,
    palette: &BTreeMap<String, usize>,
) -> Result<String, String> {
    if cells.is_empty() {
        return Ok(xml.to_owned());
    }
    let doc = parse(xml)?;
    let root = doc.root_element();
    if !root.has_tag_name((SS, "worksheet")) {
        return Err("只支持标准 XLSX 工作表".into());
    }
    let data = root
        .children()
        .find(|n| n.has_tag_name((SS, "sheetData")))
        .ok_or("工作表缺少 sheetData")?;
    let mut found = HashSet::new();
    for node in data.descendants().filter(|n| n.has_tag_name((SS, "c"))) {
        if let Some(address) = node.attribute("r").filter(|r| cells.contains_key(*r)) {
            if !found.insert(address) {
                return Err(format!("表内坐标重复：{address}"));
            }
        }
    }
    if found.len() != cells.len() {
        return Err("无法定位所有匹配的原始单元格".into());
    }
    let mut by_color: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (address, color) in cells {
        by_color.entry(color).or_default().push(address);
    }
    let mut rules = String::new();
    let mut priority = 0u32;
    for (color, addresses) in by_color {
        for batch in addresses.chunks(256) {
            priority += 1;
            write!(rules, r#"<conditionalFormatting xmlns="{SS}" sqref="{}"><cfRule type="expression" dxfId="{}" priority="{priority}"><formula>TRUE()</formula></cfRule></conditionalFormatting>"#, batch.join(" "), palette[color]).unwrap();
        }
    }
    let mut edits = Vec::new();
    for rule in root
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "cfRule")
    {
        if let Some(attr) = rule.attribute_node("priority") {
            let shifted = attr
                .value()
                .parse::<u32>()
                .ok()
                .and_then(|n| n.checked_add(priority))
                .ok_or("不支持的条件格式优先级")?;
            edits.push((attr.range_value(), shifted.to_string()));
        }
    }
    // OOXML puts conditionalFormatting immediately after phoneticPr / mergeCells
    // and before dataValidations, hyperlinks, printing options, drawings, etc.
    let preceding = root
        .children()
        .filter(|n| {
            n.is_element()
                && matches!(
                    n.tag_name().name(),
                    "sheetData"
                        | "sheetCalcPr"
                        | "sheetProtection"
                        | "protectedRanges"
                        | "scenarios"
                        | "autoFilter"
                        | "sortState"
                        | "dataConsolidate"
                        | "customSheetViews"
                        | "mergeCells"
                        | "phoneticPr"
                )
        })
        .last()
        .unwrap();
    let pos = preceding.range().end;
    edits.push((pos..pos, rules));
    apply(xml, edits)
}

fn legend_xml(
    legend: &BTreeMap<(String, String), usize>,
    mixed: usize,
    palette: &BTreeMap<String, usize>,
) -> Result<String, String> {
    let mut xml = format!(
        r#"<worksheet xmlns="{SS}"><cols><col min="1" max="1" width="45" customWidth="1"/><col min="2" max="2" width="24" customWidth="1"/></cols><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>供应商 / 标注</t></is></c><c r="B1" t="inlineStr"><is><t>匹配记录数</t></is></c></row>"#
    );
    let mut colors = Cells::new();
    for (i, ((name, color), count)) in legend.iter().enumerate() {
        let row = i + 2;
        write!(xml, r#"<row r="{row}"><c r="A{row}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c><c r="B{row}"><v>{count}</v></c></row>"#,xml_escape(name)).unwrap();
        colors.insert(format!("A{row}"), color.clone());
    }
    if mixed > 0 {
        let row = legend.len() + 2;
        write!(xml,r#"<row r="{row}"><c r="A{row}" t="inlineStr"><is><t>同一单元格含多个供应商或匹配结果</t></is></c><c r="B{row}" t="inlineStr"><is><t>{mixed} 个单元格</t></is></c></row>"#).unwrap();
        colors.insert(format!("A{row}"), MIXED.to_owned());
    }
    xml.push_str("</sheetData></worksheet>");
    annotate_sheet(&xml, &colors, palette)
}

pub fn write_annotated_copy(
    source: &Path,
    output: &Path,
    rows: &[SpreadsheetTraceRow],
) -> Result<(), String> {
    annotate_package(source, output, rows)
        .map_err(|e| format!("无法生成原表标注副本：{e}。可导出寻源结果表。"))
}

fn annotate_package(
    source: &Path,
    output: &Path,
    rows: &[SpreadsheetTraceRow],
) -> Result<(), String> {
    if rows.len() > 100_000 {
        return Err("标注记录超过 10 万条".into());
    }
    let file = File::open(source).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() > MAX_XML {
        return Err("文件超过 64 MiB".into());
    }
    let mut archive = ZipArchive::new(file).map_err(|e| e.to_string())?;
    if archive
        .file_names()
        .any(|name| name.to_ascii_lowercase().starts_with("_xmlsignatures/"))
    {
        return Err("原工作簿含数字签名".into());
    }
    if archive.len() > 8192 {
        return Err("工作簿内文件过多".into());
    }
    let mut total = 0u64;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).map_err(|e| e.to_string())?;
        total = total.checked_add(entry.size()).ok_or("文件过大")?;
        if total > MAX_TOTAL || entry.encrypted() {
            return Err("压缩包已加密或展开后超过 256 MiB".into());
        }
    }

    let mut sheets: HashMap<&str, Cells> = HashMap::new();
    let mut owners = HashMap::new();
    let mut mixed_cells = HashSet::new();
    let mut legend = BTreeMap::new();
    let mut palette = BTreeMap::new();
    for row in rows {
        if !valid_color(&row.color) || cell_number(&row.cell).is_none() {
            return Err("无效的标注颜色或坐标".into());
        }
        *legend
            .entry((row.supplier.clone(), row.color.clone()))
            .or_insert(0) += 1;
        palette.insert(row.color.clone(), 0);
        let key = (row.sheet.as_str(), row.cell.as_str());
        let owner = (row.supplier.as_str(), row.status.as_str());
        if owners.insert(key, owner).is_some_and(|prev| prev != owner) {
            mixed_cells.insert(key);
        }
        sheets
            .entry(&row.sheet)
            .or_default()
            .insert(row.cell.clone(), row.color.clone());
    }
    for &(sheet, cell) in &mixed_cells {
        sheets
            .get_mut(sheet)
            .unwrap()
            .insert(cell.to_owned(), MIXED.to_owned());
    }
    if !mixed_cells.is_empty() {
        palette.insert(MIXED.to_owned(), 0);
    }

    let workbook = read_xml(&mut archive, WORKBOOK)?;
    let workbook_doc = parse(&workbook)?;
    let list = workbook_doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name((SS, "sheets")))
        .ok_or("不支持的工作簿结构")?;
    let entries: Vec<_> = list
        .children()
        .filter(|n| n.has_tag_name((SS, "sheet")))
        .collect();
    if entries.len() > 256 {
        return Err("工作表超过 256 张".into());
    }
    let rels = read_xml(&mut archive, BOOK_RELS)?;
    let rels_doc = parse(&rels)?;
    let mut relmap = HashMap::new();
    let mut styles_path = None;
    for r in rels_doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name((PACKAGE_REL, "Relationship")))
    {
        let id = r.attribute("Id").ok_or("工作簿关系缺少编号")?;
        if relmap.insert(id, r).is_some() {
            return Err("工作簿关系编号重复".into());
        }
        if r.attribute("Type") == Some(&format!("{REL}/styles")) {
            if styles_path.is_some() || r.attribute("TargetMode") == Some("External") {
                return Err("样式关系重复或指向外部文件".into());
            }
            styles_path = Some(relationship_target(
                r.attribute("Target").ok_or("样式关系无目标")?,
            )?);
        }
    }
    let mut names = HashSet::new();
    let mut max_id = 0u32;
    let mut targets = HashMap::new();
    for sheet in entries {
        let name = sheet.attribute("name").ok_or("工作表缺少名称")?;
        names.insert(name.to_lowercase());
        max_id = max_id.max(
            sheet
                .attribute("sheetId")
                .and_then(|s| s.parse().ok())
                .ok_or("无效 sheetId")?,
        );
        if let Some(cells) = sheets.remove(name) {
            let rel = relmap
                .get(sheet.attribute((REL, "id")).ok_or("工作表关系无编号")?)
                .ok_or("工作表关系缺失")?;
            if rel.attribute("Type") != Some(&format!("{REL}/worksheet"))
                || rel.attribute("TargetMode") == Some("External")
            {
                return Err(format!("不支持的工作表类型：{name}"));
            }
            let target = relationship_target(rel.attribute("Target").ok_or("工作表关系无目标")?)?;
            if archive.index_for_name(&target).is_none() || targets.insert(target, cells).is_some()
            {
                return Err("工作表文件缺失或重复".into());
            }
        }
    }
    if !sheets.is_empty() {
        return Err("来源工作表与原文件不一致".into());
    }
    let legend_id = max_id.checked_add(1).ok_or("工作表编号溢出")?;
    let legend_name = (1..)
        .map(|i| {
            if i == 1 {
                "供应商颜色图例".into()
            } else {
                format!("供应商颜色图例 {i}")
            }
        })
        .find(|n| !names.contains(n))
        .unwrap();
    let legend_rid = (1..)
        .map(|i| format!("rId{i}"))
        .find(|id| !relmap.contains_key(id.as_str()))
        .unwrap();
    let legend_path = (1..)
        .map(|i| format!("xl/worksheets/supplierLegend{i}.xml"))
        .find(|p| archive.index_for_name(p).is_none())
        .unwrap();
    let types_xml = read_xml(&mut archive, TYPES)?;
    let types_doc = parse(&types_xml)?;
    if !types_doc
        .root_element()
        .has_tag_name((CONTENT_TYPES, "Types"))
    {
        return Err("无效的工作簿内容类型".into());
    }
    let mut rel_additions = format!(
        r#"<Relationship xmlns="{PACKAGE_REL}" Id="{legend_rid}" Type="{REL}/worksheet" Target="/{legend_path}"/>"#
    );
    let mut type_additions = format!(
        r#"<Override xmlns="{CONTENT_TYPES}" PartName="/{legend_path}" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
    );
    let (styles_path, original_styles) = if let Some(path) = styles_path {
        let styles = read_xml(&mut archive, &path)?;
        (path, styles)
    } else {
        let path = "xl/styles.xml";
        if archive.index_for_name(path).is_some()
            || types_doc
                .descendants()
                .any(|n| n.attribute("PartName") == Some("/xl/styles.xml"))
        {
            return Err("已有样式部件与工作簿关系不一致".into());
        }
        let id = (1..)
            .map(|i| format!("rId{i}"))
            .find(|id| id != &legend_rid && !relmap.contains_key(id.as_str()))
            .unwrap();
        write!(rel_additions, r#"<Relationship xmlns="{PACKAGE_REL}" Id="{id}" Type="{REL}/styles" Target="/{path}"/>"#).unwrap();
        write!(type_additions, r#"<Override xmlns="{CONTENT_TYPES}" PartName="/{path}" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>"#).unwrap();
        (
            path.to_owned(),
            format!(
                r#"<styleSheet xmlns="{SS}"><fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#
            ),
        )
    };
    let styles = add_differential_formats(&original_styles, &mut palette)?;
    let sheet_addition = format!(
        r#"<sheet xmlns="{SS}" xmlns:r="{REL}" name="{legend_name}" sheetId="{legend_id}" r:id="{legend_rid}"/>"#
    );
    let mut replacements = BTreeMap::from([
        (styles_path, styles),
        (
            WORKBOOK.into(),
            apply(
                &workbook,
                vec![append_child(&workbook, list, sheet_addition)?],
            )?,
        ),
        (
            BOOK_RELS.into(),
            apply(
                &rels,
                vec![append_child(&rels, rels_doc.root_element(), rel_additions)?],
            )?,
        ),
        (
            TYPES.into(),
            apply(
                &types_xml,
                vec![append_child(
                    &types_xml,
                    types_doc.root_element(),
                    type_additions,
                )?],
            )?,
        ),
        (
            legend_path,
            legend_xml(&legend, mixed_cells.len(), &palette)?,
        ),
    ]);
    let mut writer = ZipWriter::new(File::create(output).map_err(|e| e.to_string())?);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for i in 0..archive.len() {
        let name = archive
            .name_for_index(i)
            .ok_or("压缩包索引失效")?
            .to_owned();
        let changed = if let Some(cells) = targets.remove(&name) {
            Some(annotate_sheet(
                &read_xml(&mut archive, &name)?,
                &cells,
                &palette,
            )?)
        } else {
            replacements.remove(&name)
        };
        if let Some(xml) = changed {
            writer
                .start_file(name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(xml.as_bytes())
                .map_err(|e| e.to_string())?;
        } else {
            writer
                .raw_copy_file(archive.by_index_raw(i).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        }
    }
    for (name, xml) in replacements {
        writer
            .start_file(name, options)
            .map_err(|e| e.to_string())?;
        writer
            .write_all(xml.as_bytes())
            .map_err(|e| e.to_string())?;
    }
    writer.finish().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{open_workbook_auto, Reader};
    use rust_xlsxwriter::{ConditionalFormatFormula, Format, Workbook};

    fn row(sheet: &str, address: &str, name: &str, color: &str) -> SpreadsheetTraceRow {
        SpreadsheetTraceRow {
            sheet: sheet.into(),
            cell: address.into(),
            sn: "00123".into(),
            supplier: name.into(),
            status: "matched".into(),
            color: color.into(),
        }
    }

    #[test]
    fn copy_preserves_workbook_parts_and_overlays_the_original_cells() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.xlsx");
        let output = dir.path().join("output.xlsx");
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        let name = "机房 & A";
        sheet.set_name(name).unwrap();
        let original_format = Format::new().set_bold().set_num_format("00000");
        sheet
            .write_number_with_format(0, 0, 123, &original_format)
            .unwrap();
        sheet.write_formula(1, 1, "=A1+1").unwrap();
        sheet
            .merge_range(3, 0, 3, 3, "保留合并区域", &original_format)
            .unwrap();
        sheet.set_column_width(0, 26).unwrap();
        sheet
            .add_conditional_format(
                0,
                0,
                0,
                0,
                &ConditionalFormatFormula::new()
                    .set_rule("=A1>0")
                    .set_format(&original_format),
            )
            .unwrap();
        workbook
            .add_worksheet()
            .set_name("供应商颜色图例")
            .unwrap()
            .write_string(1, 1, "保留")
            .unwrap();
        workbook.save(&source).unwrap();
        let before = std::fs::read(&source).unwrap();
        let rows = [
            row(name, "A1", "供应商 & 一", "#B2CDEF"),
            row(name, "B2", "供应商 & 一", "#B2CDEF"),
            row(name, "B2", "供应商 <二>", "#DDCCBB"),
        ];
        write_annotated_copy(&source, &output, &rows).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), before);
        let mut a = ZipArchive::new(File::open(&source).unwrap()).unwrap();
        let mut b = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        let original = read_xml(&mut a, "xl/worksheets/sheet1.xml").unwrap();
        let modified = read_xml(&mut b, "xl/worksheets/sheet1.xml").unwrap();
        let orig_doc = parse(&original).unwrap();
        let dest_doc = parse(&modified).unwrap();
        for tag in ["cols", "sheetData", "mergeCells"] {
            let before = orig_doc
                .descendants()
                .find(|n| n.has_tag_name((SS, tag)))
                .unwrap();
            let after = dest_doc
                .descendants()
                .find(|n| n.has_tag_name((SS, tag)))
                .unwrap();
            assert_eq!(&original[before.range()], &modified[after.range()]);
        }
        let styles = read_xml(&mut b, "xl/styles.xml").unwrap();
        let styles_doc = parse(&styles).unwrap();
        let dxfs: Vec<_> = styles_doc
            .descendants()
            .filter(|n| n.has_tag_name((SS, "dxf")))
            .collect();
        let mut colors = HashMap::new();
        for rule in dest_doc
            .descendants()
            .filter(|n| n.has_tag_name((SS, "cfRule")))
        {
            let formula = rule
                .children()
                .find(|n| n.has_tag_name((SS, "formula")))
                .unwrap()
                .text()
                .unwrap();
            if formula != "TRUE()" {
                assert_eq!(rule.attribute("priority"), Some("3"));
                continue;
            }
            let id = rule.attribute("dxfId").unwrap().parse::<usize>().unwrap();
            let fill = dxfs[id]
                .descendants()
                .find(|n| n.has_tag_name((SS, "bgColor")))
                .unwrap()
                .attribute("rgb")
                .unwrap();
            colors.insert(rule.parent().unwrap().attribute("sqref").unwrap(), fill);
        }
        assert_eq!(colors["A1"], "FFB2CDEF");
        assert_eq!(colors["B2"], "FFFBBF24");
        for unchanged in [
            "xl/worksheets/sheet2.xml",
            "xl/sharedStrings.xml",
            "xl/theme/theme1.xml",
        ] {
            assert_eq!(
                read_xml(&mut a, unchanged).unwrap(),
                read_xml(&mut b, unchanged).unwrap()
            );
        }
        let mut reader = open_workbook_auto(output).unwrap();
        assert_eq!(
            reader.sheet_names(),
            [name, "供应商颜色图例", "供应商颜色图例 2"]
        );
        let legend = reader.worksheet_range("供应商颜色图例 2").unwrap();
        let labels: Vec<_> = legend.rows().map(|r| r[0].to_string()).collect();
        assert!(labels.contains(&"供应商 <二>".to_owned()));
        assert!(labels.contains(&"供应商 & 一".to_owned()));
        assert!(labels.iter().any(|s| s.contains("多个供应商")));
    }

    #[test]
    fn creates_missing_style_part_and_both_package_references() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bare.xlsx");
        let ordinary = dir.path().join("with-styles.xlsx");
        let output = dir.path().join("annotated.xlsx");
        let mut workbook = Workbook::new();
        workbook
            .add_worksheet()
            .write_string(0, 0, "00123")
            .unwrap();
        workbook.save(&ordinary).unwrap();
        let mut input = ZipArchive::new(File::open(ordinary).unwrap()).unwrap();
        let mut bare = ZipWriter::new(File::create(&source).unwrap());
        for i in 0..input.len() {
            let name = input.name_for_index(i).unwrap().to_owned();
            if name == "xl/styles.xml" {
                continue;
            }
            if name == BOOK_RELS || name == TYPES {
                let xml = read_xml(&mut input, &name).unwrap();
                let doc = parse(&xml).unwrap();
                let node = doc
                    .descendants()
                    .find(|n| {
                        n.attribute("Type") == Some(&format!("{REL}/styles"))
                            || n.attribute("PartName") == Some("/xl/styles.xml")
                    })
                    .unwrap();
                bare.start_file(name, SimpleFileOptions::default()).unwrap();
                bare.write_all(
                    apply(&xml, vec![(node.range(), String::new())])
                        .unwrap()
                        .as_bytes(),
                )
                .unwrap();
            } else {
                bare.raw_copy_file(input.by_index_raw(i).unwrap()).unwrap();
            }
        }
        bare.finish().unwrap();
        let row = row("Sheet1", "A1", "测试方", "#AABBCC");
        write_annotated_copy(&source, &output, &[row]).unwrap();
        let mut annotated = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        let styles = read_xml(&mut annotated, "xl/styles.xml").unwrap();
        let parsed = parse(&styles).unwrap();
        let bg = parsed
            .descendants()
            .find(|n| n.has_tag_name((SS, "bgColor")))
            .unwrap();
        assert_eq!(bg.attribute("rgb"), Some("FFAABBCC"));
        assert!(bg.parent().unwrap().has_tag_name((SS, "patternFill")));
        let rels = read_xml(&mut annotated, BOOK_RELS).unwrap();
        assert!(parse(&rels)
            .unwrap()
            .descendants()
            .any(|r| r.attribute("Type") == Some(&format!("{REL}/styles"))
                && r.attribute("Target") == Some("/xl/styles.xml")));
        let types = read_xml(&mut annotated, TYPES).unwrap();
        assert!(parse(&types)
            .unwrap()
            .descendants()
            .any(|r| r.attribute("PartName") == Some("/xl/styles.xml")
                && r.attribute("ContentType")
                    == Some(
                        "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"
                    )));
        let mut reader = open_workbook_auto(output).unwrap();
        assert_eq!(
            reader.worksheet_range("Sheet1").unwrap()[(0, 0)].to_string(),
            "00123"
        );
    }

    #[test]
    fn rejects_unlocatable_cells_or_sheet_instead_of_silently_skipping() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("input.xlsx");
        let mut book = Workbook::new();
        book.add_worksheet().write_string(0, 0, "SN").unwrap();
        book.save(&source).unwrap();
        for target in [
            row("Sheet1", "A2", "供应商", "#DDEEFF"),
            row("不存在", "A1", "供应商", "#DDEEFF"),
        ] {
            let err = write_annotated_copy(&source, &dir.path().join("annotated.xlsx"), &[target])
                .unwrap_err();
            assert!(err.contains("可导出寻源结果表"));
        }
    }
}
