//! Desktop orchestration for 表格 SN 寻源. Only candidate values go to the network service.
use super::network_client::NetworkClient;
use super::spreadsheet_annotation::write_annotated_copy;
use super::spreadsheet_trace::{
    read_trace_spreadsheet, write_trace_workbook, SpreadsheetSnCell, SpreadsheetTraceRow,
};
use super::supplier_lookup::SupplierMatch;
use super::OfflineDatabase;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tempfile::{Builder, NamedTempFile};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const PALETTE: [&str; 12] = [
    "#BFDBFE", "#BBF7D0", "#FBCFE8", "#DDD6FE", "#FDE68A", "#A5F3FC", "#FED7AA", "#D9F99D",
    "#C7D2FE", "#FECACA", "#99F6E4", "#F5D0FE",
];
const UNKNOWN_COLOR: &str = "#E2E8F0";
const AMBIGUOUS_COLOR: &str = "#FCA5A5";

#[derive(Serialize)]
pub struct SpreadsheetTraceResult {
    rows: Vec<SpreadsheetTraceRow>,
    unique_sn_count: usize,
    source_sha256: String,
}

struct SourceWorkbook {
    snapshot: NamedTempFile,
    sha256: String,
    cells: Vec<SpreadsheetSnCell>,
}

fn read_source(source: &Path, expected: Option<&str>) -> Result<SourceWorkbook, String> {
    let extension = source
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "xls" | "xlsx") {
        return Err("请选择 .xlsx 或 .xls 工作簿".into());
    }
    let mut input = File::open(source).map_err(|e| format!("无法读取源表格：{e}"))?;
    let mut snapshot = Builder::new()
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|e| format!("无法创建临时文件：{e}"))?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hash = Sha256::new();
    let mut size = 0;
    loop {
        let n = input
            .read(&mut buffer)
            .map_err(|e| format!("读取源表格失败：{e}"))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > MAX_BYTES {
            return Err("表格超过 64 MiB，请拆分后重试".into());
        }
        hash.update(&buffer[..n]);
        snapshot
            .write_all(&buffer[..n])
            .map_err(|e| format!("暂存源表格失败：{e}"))?;
    }
    let sha256 = format!("{:x}", hash.finalize());
    if expected.is_some_and(|old| old != sha256) {
        return Err("源表格自上次查询后已改变，请重新查询再导出".into());
    }
    let cells = read_trace_spreadsheet(snapshot.path())?;
    Ok(SourceWorkbook {
        snapshot,
        sha256,
        cells,
    })
}

enum Inventory<'a> {
    Offline(&'a OfflineDatabase),
    Network(&'a NetworkClient),
}

impl Inventory<'_> {
    async fn lookup(
        &self,
        cells: &[SpreadsheetSnCell],
        password: Option<&str>,
    ) -> Result<HashMap<String, SupplierMatch>, String> {
        let barcodes: Vec<_> = cells
            .iter()
            .map(|cell| cell.token.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(String::from)
            .collect();
        match self {
            Self::Offline(db) => db.lookup_sn_suppliers(&barcodes, password).await,
            Self::Network(client) => client
                .lookup_sn_suppliers(&barcodes, password)
                .await
                .map_err(|e| e.to_string()),
        }
    }
}

fn supplier_colors(matches: &HashMap<String, SupplierMatch>) -> BTreeMap<&str, String> {
    let names: BTreeSet<_> = matches
        .values()
        .filter_map(|m| match m {
            SupplierMatch::Matched(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut used: HashSet<String> = PALETTE
        .iter()
        .copied()
        .chain([UNKNOWN_COLOR, AMBIGUOUS_COLOR, "#FBBF24"])
        .map(str::to_owned)
        .collect();
    let mut sequence = 0u32;
    names
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let color = if let Some(color) = PALETTE.get(index) {
                color.to_string()
            } else {
                // Walk all 2^18 pastel RGB combinations without cycling through the short palette.
                loop {
                    sequence = sequence.wrapping_add(104_731) & 0x3ffff;
                    let channel = |shift: u32| 158 + ((sequence >> shift) & 63);
                    let color = format!("#{:02X}{:02X}{:02X}", channel(12), channel(6), channel(0));
                    if used.insert(color.clone()) {
                        break color;
                    }
                }
            };
            (name, color)
        })
        .collect()
}

fn collect_matches(
    source: &SourceWorkbook,
    matches: &HashMap<String, SupplierMatch>,
) -> SpreadsheetTraceResult {
    let colors = supplier_colors(matches);
    let rows = source
        .cells
        .iter()
        .filter_map(|cell| {
            let (supplier, status, color) = match matches.get(&cell.token)? {
                SupplierMatch::Matched(name) => {
                    (name.as_str(), "matched", colors[name.as_str()].as_str())
                }
                SupplierMatch::MissingSupplier => {
                    ("未记录供应商", "missing_supplier", UNKNOWN_COLOR)
                }
                SupplierMatch::Ambiguous => ("供应商待确认", "ambiguous", AMBIGUOUS_COLOR),
            };
            Some(SpreadsheetTraceRow {
                sheet: cell.sheet.clone(),
                cell: cell.cell.clone(),
                sn: cell.token.clone(),
                supplier: supplier.into(),
                status: status.into(),
                color: color.into(),
            })
        })
        .collect();
    SpreadsheetTraceResult {
        rows,
        unique_sn_count: matches.len(),
        source_sha256: source.sha256.clone(),
    }
}

async fn load_source(path: PathBuf, expected: Option<String>) -> Result<SourceWorkbook, String> {
    tauri::async_runtime::spawn_blocking(move || read_source(&path, expected.as_deref()))
        .await
        .map_err(|e| format!("读取表格任务失败：{e}"))?
}

async fn preview(
    inventory: Inventory<'_>,
    source_path: String,
) -> Result<SpreadsheetTraceResult, String> {
    let source = load_source(source_path.into(), None).await?;
    let matches = inventory.lookup(&source.cells, None).await?;
    Ok(collect_matches(&source, &matches))
}

fn ensure_output_path(source: &Path, output: &Path) -> Result<(), String> {
    if !output
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsx"))
    {
        return Err("请将结果另存为 .xlsx 文件".into());
    }
    let original = source
        .canonicalize()
        .map_err(|e| format!("无法定位源表格：{e}"))?;
    if output.canonicalize().is_ok_and(|dest| dest == original) {
        return Err("结果不能覆盖源表格，请选择其他文件名".into());
    }
    Ok(())
}

async fn export(
    inventory: Inventory<'_>,
    source_path: String,
    source_sha256: String,
    path: String,
    password: String,
    annotate_original: bool,
) -> Result<(), String> {
    let source_path = PathBuf::from(source_path);
    let path = PathBuf::from(path);
    ensure_output_path(&source_path, &path)?;
    if annotate_original
        && !source_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsx"))
    {
        return Err("原表标色副本仅支持 .xlsx，请选择彩色匹配清单".into());
    }
    if password.is_empty() {
        return Err("请输入导出密码".into());
    }
    let source = load_source(source_path, Some(source_sha256)).await?;
    let matches = inventory.lookup(&source.cells, Some(&password)).await?;
    if matches.is_empty() {
        return Err("当前库存中没有匹配的 SN，请重新查询".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let rows = collect_matches(&source, &matches).rows;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let output = Builder::new()
            .suffix(".xlsx")
            .tempfile_in(parent)
            .map_err(|e| format!("无法在目标目录创建文件：{e}"))?;
        if annotate_original {
            write_annotated_copy(source.snapshot.path(), output.path(), &rows)?;
        } else {
            write_trace_workbook(output.path(), &rows)?;
        }
        output
            .persist(&path)
            .map_err(|e| format!("保存结果失败：{e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("生成结果任务失败：{e}"))?
}

#[tauri::command]
pub async fn v2_trace_spreadsheet(
    database: tauri::State<'_, OfflineDatabase>,
    source_path: String,
) -> Result<SpreadsheetTraceResult, String> {
    preview(Inventory::Offline(&database), source_path).await
}
#[tauri::command]
pub async fn v2_network_trace_spreadsheet(
    client: tauri::State<'_, NetworkClient>,
    source_path: String,
) -> Result<SpreadsheetTraceResult, String> {
    preview(Inventory::Network(&client), source_path).await
}
#[tauri::command]
pub async fn v2_export_spreadsheet_trace(
    database: tauri::State<'_, OfflineDatabase>,
    source_path: String,
    source_sha256: String,
    path: String,
    password: String,
    annotate_original: bool,
) -> Result<(), String> {
    export(
        Inventory::Offline(&database),
        source_path,
        source_sha256,
        path,
        password,
        annotate_original,
    )
    .await
}
#[tauri::command]
pub async fn v2_network_export_spreadsheet_trace(
    client: tauri::State<'_, NetworkClient>,
    source_path: String,
    source_sha256: String,
    path: String,
    password: String,
    annotate_original: bool,
) -> Result<(), String> {
    export(
        Inventory::Network(&client),
        source_path,
        source_sha256,
        path,
        password,
        annotate_original,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::application::{
        CatalogPartyRole, CreateCatalogPartyRequest, CreateCatalogProductRequest,
        PostReceiptRequest,
    };
    use calamine::{open_workbook_auto, Reader};
    use rust_xlsxwriter::Workbook;

    #[tokio::test]
    async fn scans_all_sheets_and_exports_only_after_checking_source_and_password() {
        let dir = tempfile::tempdir().unwrap();
        let database = OfflineDatabase::open(&dir.path().join("inventory.sqlite3"))
            .await
            .unwrap();
        database
            .create_catalog_product(CreateCatalogProductRequest {
                code: "SSD".into(),
                name: "固态硬盘".into(),
                serial_prefix: None,
                serial_forbidden_chars: String::new(),
            })
            .await
            .unwrap();
        for (name, role) in [
            ("测试货主", CatalogPartyRole::GoodsOwner),
            ("供应商甲", CatalogPartyRole::Supplier),
            ("供应商乙", CatalogPartyRole::Supplier),
        ] {
            database
                .create_catalog_party(CreateCatalogPartyRequest {
                    display_name: name.into(),
                    role,
                })
                .await
                .unwrap();
        }
        for (sn, supplier) in [("000001", "供应商甲"), ("SN-B2", "供应商乙")] {
            database
                .post_receipt(PostReceiptRequest {
                    request_id: sn.into(),
                    idempotency_key: sn.into(),
                    receipt_no: sn.into(),
                    owner_name: "测试货主".into(),
                    supplier_name: supplier.into(),
                    sku_code: "SSD".into(),
                    sku_name: "固态硬盘".into(),
                    source_reference: None,
                    received_at: "2026-12-06T09:00:00Z".into(),
                    actor_id: "测试".into(),
                    barcodes: vec![sn.into()],
                    notes: None,
                    warranty: None,
                    quality_prechecked: false,
                    quality_precheck_notes: None,
                })
                .await
                .unwrap();
        }
        let source = dir.path().join("客户盘点.xlsx");
        let plain = source.to_str().unwrap();
        let mut workbook = Workbook::new();
        let first = workbook.add_worksheet();
        first.set_name("机房一").unwrap();
        first.write_string(0, 0, "001").unwrap();
        first.write_string(2, 1, "000001").unwrap();
        first.write_string(4, 3, "sn-b2").unwrap();
        let second = workbook.add_worksheet();
        second.set_name("复核").unwrap();
        second.write_string(1, 0, "000001，SN-B2").unwrap();
        workbook.save(&source).unwrap();

        let result = preview(Inventory::Offline(&database), plain.into())
            .await
            .unwrap();
        assert_eq!(result.unique_sn_count, 2);
        assert_eq!(result.rows.len(), 4);
        assert_eq!(result.rows[0].cell, "B3");
        assert_eq!(result.rows[0].sn, "000001");
        assert_eq!(result.rows[0].supplier, "供应商甲");
        assert_eq!(result.rows[1].supplier, "供应商乙");
        assert_ne!(result.rows[0].color, result.rows[1].color);
        assert_eq!(result.rows[0].color, result.rows[2].color);
        let original = std::fs::read(&source).unwrap();
        let report = dir.path().join("结果.xlsx");
        let save = |target: &Path, password: &str, annotated| {
            export(
                Inventory::Offline(&database),
                plain.into(),
                result.source_sha256.clone(),
                target.to_string_lossy().into_owned(),
                password.into(),
                annotated,
            )
        };
        assert!(save(&source, "admin", true).await.is_err());
        std::fs::write(&report, b"prior contents").unwrap();
        assert!(save(&report, "incorrect", false).await.is_err());
        assert_eq!(std::fs::read(&report).unwrap(), b"prior contents");
        save(&report, "admin", false).await.unwrap();
        let sheet = open_workbook_auto(&report)
            .unwrap()
            .worksheet_range_at(0)
            .unwrap()
            .unwrap();
        assert_eq!(sheet.height(), 5);
        assert_eq!(sheet[(1, 2)].to_string(), "000001");

        let marked = dir.path().join("副本.xlsx");
        save(&marked, "admin", true).await.unwrap();
        let mut marked = open_workbook_auto(&marked).unwrap();
        assert_eq!(marked.sheet_names().len(), 3);
        assert_eq!(
            marked
                .worksheet_range("机房一")
                .unwrap()
                .get_value((2, 1))
                .unwrap()
                .to_string(),
            "000001"
        );
        assert_eq!(std::fs::read(&source).unwrap(), original);
        let report_before = std::fs::read(&report).unwrap();
        std::fs::write(&source, b"changed").unwrap();
        assert!(save(&report, "admin", false)
            .await
            .unwrap_err()
            .contains("改变"));
        assert_eq!(std::fs::read(&report).unwrap(), report_before);
        database.pool().close().await;
    }
}
