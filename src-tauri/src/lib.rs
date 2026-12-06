pub mod activation;
pub mod v2;

use calamine::{open_workbook_auto, Data, Reader};
use rodio::{source::SineWave, DeviceSinkBuilder, MixerDeviceSink, Source};
use rust_xlsxwriter::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::Manager;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

#[derive(Default, Serialize, Deserialize, Clone)]
pub struct AppData {
    // barcode -> shipment record
    pub shipments: HashMap<String, ShipmentRecord>,
    // barcode -> return time
    pub returns: HashMap<String, String>,
    pub is_dirty: bool,
}

#[derive(Default, Serialize, Deserialize, Clone)]
pub struct ShipmentRecord {
    pub customer: String,
    pub shipment_time: String,
}

pub struct AppState {
    pub data: Mutex<AppData>,
    pub mixer_handle: Option<MixerDeviceSink>,
}

#[tauri::command]
fn get_activation_status(app: tauri::AppHandle) -> activation::ActivationStatus {
    activation::activation_status(&app)
}

#[tauri::command]
fn activate_license(
    app: tauri::AppHandle,
    activation_code: String,
) -> Result<activation::ActivationStatus, String> {
    activation::activate_license(&app, &activation_code)
}

#[tauri::command]
fn deactivate_license(app: tauri::AppHandle) -> Result<activation::ActivationStatus, String> {
    activation::deactivate_license(&app)
}

#[tauri::command]
fn play_beep(app: tauri::AppHandle, state: tauri::State<AppState>) -> Result<(), String> {
    activation::require_activated(&app)?;
    if let Some(handle) = &state.mixer_handle {
        // 使用 2000Hz 的高频音，非常尖锐，适合嘈杂环境
        // 播放两个连续的短促尖鸣声
        let beep1 = SineWave::new(2000.0)
            .take_duration(Duration::from_millis(100))
            .amplify(0.3);
        let beep2 = SineWave::new(2000.0)
            .delay(Duration::from_millis(150)) // 在 150ms 后播放第二声，形成 50ms 间隔
            .take_duration(Duration::from_millis(250)) // 延时 150ms + 100ms 鸣叫
            .amplify(0.3);

        // 直接将两个源加入混音器，混音器会自动处理并发/延时播放
        // Mixer::add 要求 T: Source + Send + 'static
        handle.mixer().add(beep1);
        handle.mixer().add(beep2);
    }
    Ok(())
}

#[tauri::command]
fn check_shipment(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
    barcode: String,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    if data.shipments.contains_key(&barcode) {
        return Err(format!("此货 {} 已经扫描过出货", barcode));
    }
    Ok(())
}

#[tauri::command]
fn check_return(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
    barcode: String,
) -> Result<String, String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    let shipment = data
        .shipments
        .get(&barcode)
        .ok_or_else(|| format!("找不到此货 {}, 不是我们的货", barcode))?;
    if data.returns.contains_key(&barcode) {
        return Err(format!("此货 {} 已经扫描过退货", barcode));
    }
    Ok(shipment.customer.clone())
}

#[derive(Serialize)]
pub struct ReturnLookupResult {
    pub barcode: String,
    pub customer: String,
    pub shipment_time: String,
    pub is_returned: bool,
    pub return_time: Option<String>,
}

#[tauri::command]
fn lookup_return(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
    barcode: String,
) -> Result<ReturnLookupResult, String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    let shipment = data
        .shipments
        .get(&barcode)
        .ok_or_else(|| format!("找不到此货 {}, 不是我们的货", barcode))?;
    let return_time = data.returns.get(&barcode).cloned();
    let is_returned = return_time.is_some();

    Ok(ReturnLookupResult {
        barcode: barcode.clone(),
        customer: shipment.customer.clone(),
        shipment_time: shipment.shipment_time.clone(),
        is_returned,
        return_time,
    })
}

#[tauri::command]
fn commit_shipment_batch(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
    customer: String,
    shipment_time: String,
    barcodes: Vec<String>,
) -> Result<String, String> {
    activation::require_activated(&app)?;
    let customer = customer.trim().to_string();
    if customer.is_empty() {
        return Err("请输入客户名称".into());
    }
    let shipment_time = normalize_record_time(&shipment_time);
    if shipment_time.is_empty() {
        return Err("请选择出货时间".into());
    }

    let mut data = state.data.lock().unwrap();
    let mut added = 0;
    for bc in barcodes {
        if !data.shipments.contains_key(&bc) {
            data.shipments.insert(
                bc,
                ShipmentRecord {
                    customer: customer.clone(),
                    shipment_time: shipment_time.clone(),
                },
            );
            added += 1;
        }
    }
    if added > 0 {
        data.is_dirty = true;
    }
    Ok(format!("成功录入 {} 件货物", added))
}

#[tauri::command]
fn commit_return_batch(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
    barcodes: Vec<String>,
    return_time: String,
) -> Result<String, String> {
    activation::require_activated(&app)?;
    let return_time = normalize_record_time(&return_time);
    if return_time.is_empty() {
        return Err("请选择退货时间".into());
    }

    let mut data = state.data.lock().unwrap();
    let mut added = 0;
    for bc in barcodes {
        if data.shipments.contains_key(&bc) && !data.returns.contains_key(&bc) {
            data.returns.insert(bc, return_time.clone());
            added += 1;
        }
    }
    if added > 0 {
        data.is_dirty = true;
    }
    Ok(format!("成功退货 {} 件货物", added))
}

#[derive(Serialize)]
pub struct Summary {
    pub total_shipments: usize,
    pub total_returns: usize,
    pub total_delivered: usize,
    pub return_time_stats: Vec<ReturnTimeCustomerStat>,
    pub customer_stats: Vec<CustomerStat>,
}

#[derive(Serialize, Clone)]
pub struct ReturnTimeCustomerStat {
    pub return_time: String,
    pub customer: String,
    pub return_count: usize,
}

#[derive(Serialize)]
pub struct CustomerStat {
    pub name: String,
    pub shipment_count: usize,
    pub return_count: usize,
    pub delivered_count: usize,
}

fn build_summary(data: &AppData) -> Summary {
    let mut stats: HashMap<String, CustomerStat> = HashMap::new();

    for shipment in data.shipments.values() {
        stats
            .entry(shipment.customer.clone())
            .or_insert(CustomerStat {
                name: shipment.customer.clone(),
                shipment_count: 0,
                return_count: 0,
                delivered_count: 0,
            })
            .shipment_count += 1;
    }

    for barcode in data.returns.keys() {
        if let Some(shipment) = data.shipments.get(barcode) {
            stats
                .entry(shipment.customer.clone())
                .or_insert(CustomerStat {
                    name: shipment.customer.clone(),
                    shipment_count: 0,
                    return_count: 0,
                    delivered_count: 0,
                })
                .return_count += 1;
        }
    }

    let mut customer_stats: Vec<_> = stats.into_values().collect();
    for stat in &mut customer_stats {
        stat.delivered_count = stat.shipment_count.saturating_sub(stat.return_count);
    }
    customer_stats.sort_by(|a, b| b.shipment_count.cmp(&a.shipment_count));

    Summary {
        total_shipments: data.shipments.len(),
        total_returns: data.returns.len(),
        total_delivered: data.shipments.len().saturating_sub(data.returns.len()),
        return_time_stats: build_return_time_customer_stats(data.returns.iter().filter_map(
            |(barcode, return_time)| {
                data.shipments
                    .get(barcode)
                    .map(|shipment| (return_time.as_str(), shipment.customer.as_str()))
            },
        )),
        customer_stats,
    }
}

#[tauri::command]
fn get_summary(app: tauri::AppHandle, state: tauri::State<AppState>) -> Result<Summary, String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    Ok(build_summary(&data))
}

#[tauri::command]
async fn get_excel_columns(app: tauri::AppHandle, path: String) -> Result<Vec<String>, String> {
    activation::require_activated(&app)?;
    let mut workbook = open_workbook_auto(path).map_err(|e| e.to_string())?;
    let sheet_name = workbook
        .sheet_names()
        .get(0)
        .ok_or("文件中没有工作表")?
        .clone();
    let range = workbook
        .worksheet_range(&sheet_name)
        .map_err(|e| format!("无法读取工作表: {}", e))?;

    if let Some(first_row) = range.rows().next() {
        let columns = first_row.iter().map(|cell| cell.to_string()).collect();
        Ok(columns)
    } else {
        Err("工作表是空的".into())
    }
}

fn is_ascii_date_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 10
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit()
        && bytes[4] == b'-'
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
        && bytes[7] == b'-'
        && bytes[8].is_ascii_digit()
        && bytes[9].is_ascii_digit()
}

fn is_ascii_datetime_minutes_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 16
        && is_ascii_date_bytes(&bytes[..10])
        && bytes[10] == b' '
        && bytes[11].is_ascii_digit()
        && bytes[12].is_ascii_digit()
        && bytes[13] == b':'
        && bytes[14].is_ascii_digit()
        && bytes[15].is_ascii_digit()
}

fn is_ascii_datetime_seconds_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 19
        && is_ascii_datetime_minutes_bytes(&bytes[..16])
        && bytes[16] == b':'
        && bytes[17].is_ascii_digit()
        && bytes[18].is_ascii_digit()
}

fn normalize_record_time(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }

    let mut value = value.replace('T', " ");
    if value.len() >= 20 && value.ends_with('Z') {
        value.pop();
    }

    let bytes = value.as_bytes();
    if is_ascii_date_bytes(bytes) {
        return format!("{value} 00:00:00");
    }
    if bytes.len() >= 19 && is_ascii_datetime_seconds_bytes(&bytes[..19]) {
        return value[..19].to_string();
    }
    if is_ascii_datetime_minutes_bytes(bytes) {
        return format!("{value}:00");
    }
    value
}

fn excel_datetime_to_seconds(value: calamine::ExcelDateTime) -> String {
    let (year, month, day, hour, minute, second, _) = value.to_ymd_hms_milli();
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

fn cell_to_time_text(cell: &Data) -> String {
    match cell {
        Data::DateTime(value) => excel_datetime_to_seconds(*value),
        Data::DateTimeIso(value) | Data::String(value) => normalize_record_time(value),
        Data::Empty => String::new(),
        _ => normalize_record_time(&cell.to_string()),
    }
}

#[tauri::command]
async fn import_data(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
    ship_col: String,
    shipment_time_col: Option<String>,
    return_col: String,
    return_time_col: Option<String>,
    customer_col: String,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    let mut workbook = open_workbook_auto(path).map_err(|e| e.to_string())?;
    let sheet_name = workbook
        .sheet_names()
        .get(0)
        .ok_or("文件中没有工作表")?
        .clone();
    let range = workbook
        .worksheet_range(&sheet_name)
        .map_err(|e| format!("无法读取工作表: {}", e))?;

    let mut rows = range.rows();
    let header: Vec<String> = rows
        .next()
        .ok_or("工作表为空")?
        .iter()
        .map(|c| c.to_string())
        .collect();

    let ship_idx = header
        .iter()
        .position(|c| c == &ship_col)
        .ok_or("未找到出货列")?;
    let return_idx = header
        .iter()
        .position(|c| c == &return_col)
        .ok_or("未找到退货列")?;
    let customer_idx = header
        .iter()
        .position(|c| c == &customer_col)
        .ok_or("未找到客户列")?;
    let shipment_time_idx = match shipment_time_col.as_deref().map(str::trim) {
        Some("") | None => None,
        Some(col) => Some(
            header
                .iter()
                .position(|c| c == col)
                .ok_or("未找到出货时间列")?,
        ),
    };
    let return_time_idx = match return_time_col.as_deref().map(str::trim) {
        Some("") | None => None,
        Some(col) => Some(
            header
                .iter()
                .position(|c| c == col)
                .ok_or("未找到退货时间列")?,
        ),
    };

    let mut data = state.data.lock().unwrap();
    data.shipments.clear();
    data.returns.clear();
    data.is_dirty = false;

    let mut last_customer = "未知客户".to_string();

    for row in rows {
        let ship_val = row
            .get(ship_idx)
            .map(|v| v.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        let return_val = row
            .get(return_idx)
            .map(|v| v.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        let customer_val = row
            .get(customer_idx)
            .map(|v| v.to_string())
            .unwrap_or_default()
            .trim()
            .to_string();
        let shipment_time_val = shipment_time_idx
            .and_then(|idx| row.get(idx))
            .map(cell_to_time_text)
            .unwrap_or_default()
            .trim()
            .to_string();
        let return_time_val = return_time_idx
            .and_then(|idx| row.get(idx))
            .map(cell_to_time_text)
            .unwrap_or_default()
            .trim()
            .to_string();

        if !customer_val.is_empty() {
            last_customer = customer_val;
        }

        if !ship_val.is_empty() {
            data.shipments.insert(
                ship_val,
                ShipmentRecord {
                    customer: last_customer.clone(),
                    shipment_time: shipment_time_val,
                },
            );
        }
        if !return_val.is_empty() {
            data.returns.insert(return_val, return_time_val);
        }
    }
    Ok(())
}

fn write_empty_inventory_workbook(
    path: impl Into<PathBuf>,
    sheet_name: &str,
) -> Result<(), String> {
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();
    let header_format = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xD9EAF7))
        .set_border(FormatBorder::Thin);

    let safe_sheet_name: String = sheet_name
        .chars()
        .map(|ch| match ch {
            ':' | '\\' | '/' | '?' | '*' | '[' | ']' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .take(31)
        .collect();
    let safe_sheet_name = safe_sheet_name.trim();
    if !safe_sheet_name.is_empty() {
        worksheet
            .set_name(safe_sheet_name)
            .map_err(|e| e.to_string())?;
    }

    worksheet
        .write_with_format(0, 0, "出货条码", &header_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(0, 1, "客户", &header_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(0, 2, "出货时间", &header_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(0, 3, "退货条码", &header_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(0, 4, "退货时间", &header_format)
        .map_err(|e| e.to_string())?;

    worksheet
        .set_column_width(0, 30)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(1, 20)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(2, 18)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(3, 30)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(4, 18)
        .map_err(|e| e.to_string())?;

    workbook.save(path.into()).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn has_unsaved_changes(
    app: tauri::AppHandle,
    state: tauri::State<AppState>,
) -> Result<bool, String> {
    activation::require_activated(&app)?;
    Ok(state.data.lock().unwrap().is_dirty)
}

#[tauri::command]
async fn create_new_workbook(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
    table_name: String,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    write_empty_inventory_workbook(path, &table_name)?;

    let mut data = state.data.lock().unwrap();
    data.shipments.clear();
    data.returns.clear();
    data.is_dirty = false;

    Ok(())
}

fn compare_return_times(a_time: &str, b_time: &str) -> Ordering {
    let a_missing_time = a_time.trim().is_empty();
    let b_missing_time = b_time.trim().is_empty();
    a_missing_time
        .cmp(&b_missing_time)
        .then_with(|| a_time.cmp(b_time))
}

fn compare_return_fields(a_barcode: &str, a_time: &str, b_barcode: &str, b_time: &str) -> Ordering {
    compare_return_times(a_time, b_time).then_with(|| a_barcode.cmp(b_barcode))
}

#[derive(Clone)]
struct ShipmentEntry {
    barcode: String,
    shipment_time: String,
}

fn compare_shipment_fields(a: &ShipmentEntry, b: &ShipmentEntry) -> Ordering {
    compare_return_times(&a.shipment_time, &b.shipment_time).then_with(|| a.barcode.cmp(&b.barcode))
}

fn recipient_shipment_rows(data: &AppData) -> Vec<ShipmentEntry> {
    let mut rows: Vec<_> = data
        .shipments
        .iter()
        .filter_map(|(barcode, shipment)| {
            if data.returns.contains_key(barcode) {
                None
            } else {
                Some(ShipmentEntry {
                    barcode: barcode.clone(),
                    shipment_time: shipment.shipment_time.clone(),
                })
            }
        })
        .collect();
    rows.sort_by(compare_shipment_fields);
    rows
}

fn build_return_time_customer_stats<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<ReturnTimeCustomerStat> {
    let mut counts: HashMap<(String, String), usize> = HashMap::new();
    for (return_time, customer) in entries {
        *counts
            .entry((return_time.trim().to_string(), customer.trim().to_string()))
            .or_insert(0) += 1;
    }

    let mut stats: Vec<_> = counts
        .into_iter()
        .map(
            |((return_time, customer), return_count)| ReturnTimeCustomerStat {
                return_time,
                customer,
                return_count,
            },
        )
        .collect();
    stats.sort_by(|a, b| {
        compare_return_times(&a.return_time, &b.return_time)
            .then_with(|| a.customer.cmp(&b.customer))
    });
    stats
}

fn return_time_display_label(return_time: &str) -> String {
    let return_time = return_time.trim();
    if return_time.is_empty() {
        return "未记录时间".to_string();
    }

    let mut parts = return_time.split('-');
    if let (Some(_year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        if let (Ok(month), Ok(day)) = (month.parse::<u32>(), day.parse::<u32>()) {
            return format!("{month}月{day}日");
        }
    }

    return_time.to_string()
}

fn write_return_time_customer_stats(
    worksheet: &mut Worksheet,
    start_row: u32,
    stats: &[ReturnTimeCustomerStat],
    header_format: &Format,
    text_format: &Format,
    integer_format: &Format,
    total_format: &Format,
) -> Result<u32, String> {
    if stats.is_empty() {
        return Ok(start_row);
    }

    worksheet
        .write_with_format(start_row, 0, "退货时间统计", header_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(start_row, 1, "客户", header_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(start_row, 2, "数量", header_format)
        .map_err(|e| e.to_string())?;

    let mut current_row = start_row + 1;
    let mut i = 0;
    while i < stats.len() {
        let return_time = stats[i].return_time.as_str();
        let group_start = i;
        let mut group_total = 0usize;
        while i < stats.len() && stats[i].return_time == return_time {
            group_total += stats[i].return_count;
            i += 1;
        }

        if i - group_start > 1 {
            worksheet
                .write_with_format(
                    current_row,
                    0,
                    return_time_display_label(return_time),
                    total_format,
                )
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(current_row, 1, "合计", total_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(current_row, 2, group_total as u32, total_format)
                .map_err(|e| e.to_string())?;
            current_row += 1;
        }

        for stat in &stats[group_start..i] {
            worksheet
                .write_with_format(
                    current_row,
                    0,
                    return_time_display_label(&stat.return_time),
                    text_format,
                )
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(current_row, 1, &stat.customer, text_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(current_row, 2, stat.return_count as u32, integer_format)
                .map_err(|e| e.to_string())?;
            current_row += 1;
        }
    }

    Ok(current_row)
}

#[tauri::command]
async fn export_data(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    let mut data = state.data.lock().unwrap();
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();

    let red_format = Format::new().set_font_color(Color::Red);
    let center_format = Format::new()
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter);

    worksheet
        .write(0, 0, "出货条码")
        .map_err(|e| e.to_string())?;
    worksheet.write(0, 1, "客户").map_err(|e| e.to_string())?;
    worksheet
        .write(0, 2, "出货时间")
        .map_err(|e| e.to_string())?;
    worksheet
        .write(0, 3, "退货条码")
        .map_err(|e| e.to_string())?;
    worksheet
        .write(0, 4, "退货时间")
        .map_err(|e| e.to_string())?;

    worksheet
        .set_column_width(0, 30)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(1, 20)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(2, 18)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(3, 30)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(4, 18)
        .map_err(|e| e.to_string())?;

    // Group shipments by customer
    let mut shipments_by_cust: HashMap<String, Vec<ShipmentEntry>> = HashMap::new();
    for (barcode, shipment) in &data.shipments {
        shipments_by_cust
            .entry(shipment.customer.clone())
            .or_default()
            .push(ShipmentEntry {
                barcode: barcode.clone(),
                shipment_time: shipment.shipment_time.clone(),
            });
    }

    let mut row_idx = 1;
    let mut customers: Vec<_> = shipments_by_cust.keys().collect();
    customers.sort();

    for cust in customers {
        let entries = &shipments_by_cust[cust];
        let start_row = row_idx;

        let mut active_barcodes = Vec::new();
        let mut returned_barcodes = Vec::new();
        for entry in entries {
            if let Some(return_time) = data.returns.get(&entry.barcode) {
                returned_barcodes.push((entry, return_time));
            } else {
                active_barcodes.push(entry);
            }
        }
        active_barcodes.sort_by(|a, b| compare_shipment_fields(a, b));
        returned_barcodes.sort_by(|(a_entry, a_time), (b_entry, b_time)| {
            compare_return_fields(&a_entry.barcode, a_time, &b_entry.barcode, b_time)
        });

        for entry in active_barcodes {
            worksheet
                .write(row_idx as u32, 0, &entry.barcode)
                .map_err(|e| e.to_string())?;
            worksheet
                .write(row_idx as u32, 2, &entry.shipment_time)
                .map_err(|e| e.to_string())?;
            row_idx += 1;
        }

        for (entry, _) in returned_barcodes {
            worksheet
                .write_with_format(row_idx as u32, 0, &entry.barcode, &red_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write(row_idx as u32, 2, &entry.shipment_time)
                .map_err(|e| e.to_string())?;
            row_idx += 1;
        }

        let row_count = row_idx - start_row;
        if row_count > 1 {
            worksheet
                .merge_range(
                    start_row as u32,
                    1,
                    (row_idx - 1) as u32,
                    1,
                    cust,
                    &center_format,
                )
                .map_err(|e| e.to_string())?;
        } else if row_count == 1 {
            worksheet
                .write_with_format(start_row as u32, 1, cust, &center_format)
                .map_err(|e| e.to_string())?;
        }
    }

    // Write returns list independently in Columns D-E.
    let mut returns_vec: Vec<_> = data.returns.iter().collect();
    returns_vec.sort_by(|(a_barcode, a_time), (b_barcode, b_time)| {
        compare_return_fields(a_barcode, a_time, b_barcode, b_time)
    });

    for (i, (barcode, return_time)) in returns_vec.into_iter().enumerate() {
        worksheet
            .write((i + 1) as u32, 3, barcode)
            .map_err(|e| e.to_string())?;
        worksheet
            .write((i + 1) as u32, 4, return_time)
            .map_err(|e| e.to_string())?;
    }

    workbook.save(path).map_err(|e| e.to_string())?;
    data.is_dirty = false;
    Ok(())
}

#[tauri::command]
async fn export_recipient_list(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
    column: String,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();

    match column.as_str() {
        "shipment_barcode" => {
            worksheet
                .write(0, 0, "出货条码")
                .map_err(|e| e.to_string())?;
            worksheet
                .write(0, 1, "出货时间")
                .map_err(|e| e.to_string())?;
            worksheet
                .set_column_width(0, 30)
                .map_err(|e| e.to_string())?;
            worksheet
                .set_column_width(1, 18)
                .map_err(|e| e.to_string())?;

            let mut row_idx = 1;
            for entry in recipient_shipment_rows(&data) {
                worksheet
                    .write(row_idx, 0, &entry.barcode)
                    .map_err(|e| e.to_string())?;
                worksheet
                    .write(row_idx, 1, &entry.shipment_time)
                    .map_err(|e| e.to_string())?;
                row_idx += 1;
            }
        }
        "customer" => {
            worksheet.write(0, 0, "客户").map_err(|e| e.to_string())?;
            worksheet
                .set_column_width(0, 20)
                .map_err(|e| e.to_string())?;

            let mut rows: Vec<_> = data
                .shipments
                .values()
                .map(|shipment| shipment.customer.as_str())
                .collect();
            rows.sort();
            rows.dedup();
            for (i, customer) in rows.into_iter().enumerate() {
                worksheet
                    .write((i + 1) as u32, 0, customer)
                    .map_err(|e| e.to_string())?;
            }
        }
        "return_barcode" => {
            worksheet
                .write(0, 0, "退货条码")
                .map_err(|e| e.to_string())?;
            worksheet
                .write(0, 1, "退货时间")
                .map_err(|e| e.to_string())?;
            worksheet
                .set_column_width(0, 30)
                .map_err(|e| e.to_string())?;
            worksheet
                .set_column_width(1, 18)
                .map_err(|e| e.to_string())?;

            let mut rows: Vec<_> = data.returns.iter().collect();
            rows.sort_by(|(a_barcode, a_time), (b_barcode, b_time)| {
                compare_return_fields(a_barcode, a_time, b_barcode, b_time)
            });
            for (i, (barcode, return_time)) in rows.into_iter().enumerate() {
                worksheet
                    .write((i + 1) as u32, 0, barcode)
                    .map_err(|e| e.to_string())?;
                worksheet
                    .write((i + 1) as u32, 1, return_time)
                    .map_err(|e| e.to_string())?;
            }
        }
        _ => return Err("未知的导出列".into()),
    }

    workbook.save(path).map_err(|e| e.to_string())?;
    Ok(())
}

struct CustomerStatementRow {
    customer: String,
    shipment_entries: Vec<ShipmentEntry>,
    return_entries: Vec<ReturnEntry>,
    shipment_count: usize,
    return_count: usize,
}

struct ReturnEntry {
    barcode: String,
    return_time: String,
}

fn customer_statement_row(data: &AppData, customer: &str) -> Result<CustomerStatementRow, String> {
    let mut shipment_entries: Vec<_> = data
        .shipments
        .iter()
        .filter_map(|(barcode, shipment)| {
            if shipment.customer == customer {
                Some(ShipmentEntry {
                    barcode: barcode.clone(),
                    shipment_time: shipment.shipment_time.clone(),
                })
            } else {
                None
            }
        })
        .collect();
    shipment_entries.sort_by(compare_shipment_fields);

    let mut return_entries: Vec<_> = data
        .returns
        .iter()
        .filter_map(|(barcode, return_time)| {
            if data
                .shipments
                .get(barcode)
                .is_some_and(|shipment| shipment.customer == customer)
            {
                Some(ReturnEntry {
                    barcode: barcode.clone(),
                    return_time: return_time.clone(),
                })
            } else {
                None
            }
        })
        .collect();
    return_entries.sort_by(|a, b| {
        compare_return_fields(&a.barcode, &a.return_time, &b.barcode, &b.return_time)
    });

    if shipment_entries.is_empty() && return_entries.is_empty() {
        return Err(format!("客户 {} 没有可导出的出退货数据", customer));
    }

    Ok(CustomerStatementRow {
        customer: customer.to_string(),
        shipment_count: shipment_entries.len(),
        return_count: return_entries.len(),
        shipment_entries,
        return_entries,
    })
}

fn sanitize_filename_segment(segment: &str) -> String {
    let sanitized: String = segment
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();
    let trimmed = sanitized.trim().trim_matches('.').to_string();
    if trimmed.is_empty() {
        "未命名".to_string()
    } else {
        trimmed
    }
}

fn write_customer_statement(
    path: impl Into<PathBuf>,
    rows: &[CustomerStatementRow],
    unit_price: f64,
) -> Result<(), String> {
    if rows.is_empty() {
        return Err("没有可导出的客户数据".into());
    }

    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();

    let title_format = Format::new().set_bold().set_font_size(14);
    let header_format = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xD9EAF7))
        .set_border(FormatBorder::Thin);
    let integer_format = Format::new()
        .set_num_format("0")
        .set_border(FormatBorder::Thin);
    let money_format = Format::new()
        .set_num_format("#,##0.00")
        .set_border(FormatBorder::Thin);
    let text_format = Format::new().set_border(FormatBorder::Thin).set_text_wrap();
    let total_format = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xF2F2F2))
        .set_border(FormatBorder::Thin);

    let total_shipments: usize = rows.iter().map(|row| row.shipment_count).sum();
    let total_returns: usize = rows.iter().map(|row| row.return_count).sum();
    let return_time_stats = build_return_time_customer_stats(rows.iter().flat_map(|row| {
        row.return_entries
            .iter()
            .map(|entry| (entry.return_time.as_str(), row.customer.as_str()))
    }));

    worksheet
        .merge_range(0, 0, 0, 8, "出退货清单", &title_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 0, "总数", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 1, total_shipments as u32, &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 2, "退货总数", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 3, total_returns as u32, &total_format)
        .map_err(|e| e.to_string())?;

    let mut detail_header_row = 3u32;
    if !return_time_stats.is_empty() {
        detail_header_row = write_return_time_customer_stats(
            &mut *worksheet,
            detail_header_row,
            &return_time_stats,
            &header_format,
            &text_format,
            &integer_format,
            &total_format,
        )?;
    }

    let headers = [
        "客户",
        "出货数量",
        "退货数量",
        "单价",
        "最终货款",
        "出货编码",
        "出货时间",
        "退货编码",
        "退货时间",
    ];
    for (col, header) in headers.iter().enumerate() {
        worksheet
            .write_with_format(detail_header_row, col as u16, *header, &header_format)
            .map_err(|e| e.to_string())?;
    }

    let mut current_row = detail_header_row + 1;
    for row in rows {
        let num_barcodes = row
            .shipment_entries
            .len()
            .max(row.return_entries.len())
            .max(1);
        let start_row = current_row;
        let end_row = current_row + num_barcodes as u32 - 1;

        let final_amount = (row.shipment_count as f64 - row.return_count as f64) * unit_price;

        if num_barcodes > 1 {
            worksheet
                .merge_range(start_row, 0, end_row, 0, "", &text_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 0, &row.customer, &text_format)
                .map_err(|e| e.to_string())?;

            worksheet
                .merge_range(start_row, 1, end_row, 1, "", &integer_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 1, row.shipment_count as u32, &integer_format)
                .map_err(|e| e.to_string())?;

            worksheet
                .merge_range(start_row, 2, end_row, 2, "", &integer_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 2, row.return_count as u32, &integer_format)
                .map_err(|e| e.to_string())?;

            worksheet
                .merge_range(start_row, 3, end_row, 3, "", &money_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 3, unit_price, &money_format)
                .map_err(|e| e.to_string())?;

            worksheet
                .merge_range(start_row, 4, end_row, 4, "", &money_format)
                .map_err(|e| e.to_string())?;
            let excel_start_row = start_row + 1;
            let formula = Formula::new(format!(
                "=(B{excel_start_row}-C{excel_start_row})*D{excel_start_row}"
            ))
            .set_result(format!("{final_amount:.2}"));
            worksheet
                .write_formula_with_format(start_row, 4, formula, &money_format)
                .map_err(|e| e.to_string())?;
        } else {
            worksheet
                .write_with_format(start_row, 0, &row.customer, &text_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 1, row.shipment_count as u32, &integer_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 2, row.return_count as u32, &integer_format)
                .map_err(|e| e.to_string())?;
            worksheet
                .write_with_format(start_row, 3, unit_price, &money_format)
                .map_err(|e| e.to_string())?;

            let excel_row = start_row + 1;
            let formula = Formula::new(format!("=(B{excel_row}-C{excel_row})*D{excel_row}"))
                .set_result(format!("{final_amount:.2}"));
            worksheet
                .write_formula_with_format(start_row, 4, formula, &money_format)
                .map_err(|e| e.to_string())?;
        }

        for i in 0..num_barcodes {
            let r = start_row + i as u32;
            if let Some(entry) = row.shipment_entries.get(i) {
                worksheet
                    .write_with_format(r, 5, &entry.barcode, &text_format)
                    .map_err(|e| e.to_string())?;
                worksheet
                    .write_with_format(r, 6, &entry.shipment_time, &text_format)
                    .map_err(|e| e.to_string())?;
            } else {
                worksheet
                    .write_with_format(r, 5, "", &text_format)
                    .map_err(|e| e.to_string())?;
                worksheet
                    .write_with_format(r, 6, "", &text_format)
                    .map_err(|e| e.to_string())?;
            }

            if let Some(entry) = row.return_entries.get(i) {
                worksheet
                    .write_with_format(r, 7, &entry.barcode, &text_format)
                    .map_err(|e| e.to_string())?;
                worksheet
                    .write_with_format(r, 8, &entry.return_time, &text_format)
                    .map_err(|e| e.to_string())?;
            } else {
                worksheet
                    .write_with_format(r, 7, "", &text_format)
                    .map_err(|e| e.to_string())?;
                worksheet
                    .write_with_format(r, 8, "", &text_format)
                    .map_err(|e| e.to_string())?;
            }
        }

        current_row = end_row + 1;
    }

    worksheet
        .set_column_width(0, 24)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(1, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(2, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(3, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(4, 14)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(5, 34)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(6, 18)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(7, 34)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(8, 18)
        .map_err(|e| e.to_string())?;

    workbook.save(path.into()).map_err(|e| e.to_string())?;
    Ok(())
}

fn write_total_quantity_table(path: impl Into<PathBuf>, summary: &Summary) -> Result<(), String> {
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();

    let title_format = Format::new().set_bold().set_font_size(14);
    let header_format = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xD9EAF7))
        .set_border(FormatBorder::Thin);
    let integer_format = Format::new()
        .set_num_format("0")
        .set_border(FormatBorder::Thin);
    let text_format = Format::new().set_border(FormatBorder::Thin);
    let total_format = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0xF2F2F2))
        .set_border(FormatBorder::Thin);

    worksheet
        .merge_range(0, 0, 0, 7, "总出退货数量表", &title_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 0, "总出货", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 1, summary.total_shipments as u32, &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 2, "退货总数", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 3, summary.total_returns as u32, &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 4, "客户数", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 5, summary.customer_stats.len() as u32, &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 6, "成功交货", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(1, 7, summary.total_delivered as u32, &total_format)
        .map_err(|e| e.to_string())?;

    let mut detail_header_row = 3u32;
    if !summary.return_time_stats.is_empty() {
        detail_header_row = write_return_time_customer_stats(
            &mut *worksheet,
            detail_header_row,
            &summary.return_time_stats,
            &header_format,
            &text_format,
            &integer_format,
            &total_format,
        )?;
    }

    let headers = ["客户", "出货数量", "退货数量", "成功交货数量"];
    for (col, header) in headers.iter().enumerate() {
        worksheet
            .write_with_format(detail_header_row, col as u16, *header, &header_format)
            .map_err(|e| e.to_string())?;
    }

    let mut current_row = detail_header_row + 1;
    for stat in &summary.customer_stats {
        worksheet
            .write_with_format(current_row, 0, &stat.name, &text_format)
            .map_err(|e| e.to_string())?;
        worksheet
            .write_with_format(current_row, 1, stat.shipment_count as u32, &integer_format)
            .map_err(|e| e.to_string())?;
        worksheet
            .write_with_format(current_row, 2, stat.return_count as u32, &integer_format)
            .map_err(|e| e.to_string())?;
        worksheet
            .write_with_format(current_row, 3, stat.delivered_count as u32, &integer_format)
            .map_err(|e| e.to_string())?;
        current_row += 1;
    }

    worksheet
        .write_with_format(current_row, 0, "合计", &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(
            current_row,
            1,
            summary.total_shipments as u32,
            &total_format,
        )
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(current_row, 2, summary.total_returns as u32, &total_format)
        .map_err(|e| e.to_string())?;
    worksheet
        .write_with_format(
            current_row,
            3,
            summary.total_delivered as u32,
            &total_format,
        )
        .map_err(|e| e.to_string())?;

    worksheet
        .set_column_width(0, 24)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(1, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(2, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(3, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(4, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(5, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(6, 12)
        .map_err(|e| e.to_string())?;
    worksheet
        .set_column_width(7, 12)
        .map_err(|e| e.to_string())?;

    workbook.save(path.into()).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn export_customer_statement(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
    customer: String,
    unit_price: f64,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    let row = customer_statement_row(&data, &customer)?;
    write_customer_statement(path, &[row], unit_price)
}

#[tauri::command]
async fn export_total_quantity_table(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    let data = state.data.lock().unwrap();
    let summary = build_summary(&data);
    write_total_quantity_table(path, &summary)
}

#[tauri::command]
async fn export_customer_statements_to_dir(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    directory: String,
    base_name: String,
    customers: Vec<String>,
    unit_price: f64,
) -> Result<Vec<String>, String> {
    activation::require_activated(&app)?;
    if customers.is_empty() {
        return Err("请先选择要导出的客户".into());
    }

    let data = state.data.lock().unwrap();
    let safe_base_name = sanitize_filename_segment(&base_name);
    let mut exported_paths = Vec::new();

    for customer in customers {
        let row = customer_statement_row(&data, &customer)?;
        let filename = format!(
            "{}_{}_出退货清单.xlsx",
            safe_base_name,
            sanitize_filename_segment(&customer)
        );
        let mut path = PathBuf::from(&directory);
        path.push(filename);
        write_customer_statement(path.clone(), &[row], unit_price)?;
        exported_paths.push(path.to_string_lossy().into_owned());
    }

    Ok(exported_paths)
}

#[tauri::command]
async fn v2_post_receipt(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::PostReceiptRequest,
) -> Result<v2::application::PostReceiptResponse, String> {
    activation::require_activated(&app)?;
    database
        .post_receipt(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_list_reference_catalog(
    database: tauri::State<'_, v2::OfflineDatabase>,
) -> Result<v2::application::ReferenceCatalog, String> {
    database
        .list_reference_catalog()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_create_catalog_product(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::CreateCatalogProductRequest,
) -> Result<v2::application::CatalogProduct, String> {
    activation::require_activated(&app)?;
    database
        .create_catalog_product(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_save_catalog_product(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::SaveCatalogProductRequest,
) -> Result<v2::application::CatalogProduct, String> {
    activation::require_activated(&app)?;
    database
        .save_catalog_product(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_create_catalog_party(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::CreateCatalogPartyRequest,
) -> Result<v2::application::CatalogParty, String> {
    activation::require_activated(&app)?;
    database
        .create_catalog_party(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_save_catalog_party(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::SaveCatalogPartyRequest,
) -> Result<v2::application::CatalogParty, String> {
    activation::require_activated(&app)?;
    database
        .save_catalog_party(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_inspect_legacy_workbook(
    path: String,
) -> Result<v2::legacy_import::LegacyWorkbookInfo, String> {
    let path = path.trim().to_owned();
    if path.is_empty() {
        return Err("请选择历史 Excel 文件".to_owned());
    }
    tauri::async_runtime::spawn_blocking(move || {
        v2::legacy_import::inspect_legacy_workbook(Path::new(&path))
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("读取历史 Excel 任务失败: {error}"))?
}

#[tauri::command]
async fn v2_preview_legacy_excel(
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::legacy_import::LegacyImportPreviewRequest,
) -> Result<v2::legacy_import::LegacyImportPreview, String> {
    database
        .preview_legacy_excel(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_commit_legacy_excel(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::legacy_import::LegacyImportCommitRequest,
) -> Result<v2::legacy_import::LegacyImportCommitReport, String> {
    activation::require_activated(&app)?;
    database
        .commit_legacy_excel(input)
        .await
        .map_err(|error| error.to_string())
}

const V2_PENDING_RESTORE_FILE: &str = ".inventory-v2-restore-pending.json";
const V2_RESTORE_REPORT_FILE: &str = ".inventory-v2-restore-report.json";

#[derive(Clone, Deserialize, Serialize)]
struct V2PendingRestore {
    package_path: String,
    requested_at: String,
    expected_source_instance_id: String,
    expected_source_workspace_id: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct V2RestoreReport {
    status: String,
    requested_at: String,
    completed_at: String,
    source_workspace_id: Option<String>,
    backup_exported_at: Option<String>,
    pre_restore_backup: Option<String>,
    error: Option<String>,
}

fn write_json_atomically<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("路径没有父目录: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("无法创建目录 {}: {error}", parent.display()))?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("inventory-v2-state"),
        uuid::Uuid::now_v7()
    ));
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| format!("无法创建 {}: {error}", temporary.display()))?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("无法写入 {}: {error}", temporary.display()))?;
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|error| format!("无法替换 {}: {error}", path.display()))?;
        }
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("无法发布 {}: {error}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("无法读取 {}: {error}", path.display()))?;
    if bytes.len() > 64 * 1024 {
        return Err(format!("状态文件过大: {}", path.display()));
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("无法解析 {}: {error}", path.display()))
}

async fn apply_pending_v2_restore(app_data_dir: &Path, database_path: &Path) {
    let marker_path = app_data_dir.join(V2_PENDING_RESTORE_FILE);
    if !marker_path.exists() {
        return;
    }

    let pending = read_json_file::<V2PendingRestore>(&marker_path);
    let report = match pending {
        Ok(pending) => {
            let options = v2::backup::RestoreOptions {
                expected_source_instance_id: Some(pending.expected_source_instance_id.clone()),
                expected_source_workspace_id: Some(pending.expected_source_workspace_id.clone()),
                replace_existing: true,
            };
            match v2::backup::restore_backup_to_path(
                Path::new(&pending.package_path),
                database_path,
                &options,
            )
            .await
            {
                Ok(restored) => V2RestoreReport {
                    status: "restored".to_owned(),
                    requested_at: pending.requested_at,
                    completed_at: v2::sqlite::now_utc().unwrap_or_default(),
                    source_workspace_id: Some(restored.metadata.source_workspace_id),
                    backup_exported_at: Some(restored.metadata.exported_at),
                    pre_restore_backup: restored
                        .pre_restore_backup
                        .map(|path| path.to_string_lossy().into_owned()),
                    error: None,
                },
                Err(error) => V2RestoreReport {
                    status: "failed".to_owned(),
                    requested_at: pending.requested_at,
                    completed_at: v2::sqlite::now_utc().unwrap_or_default(),
                    source_workspace_id: Some(pending.expected_source_workspace_id),
                    backup_exported_at: None,
                    pre_restore_backup: None,
                    error: Some(error.to_string()),
                },
            }
        }
        Err(error) => V2RestoreReport {
            status: "failed".to_owned(),
            requested_at: String::new(),
            completed_at: v2::sqlite::now_utc().unwrap_or_default(),
            source_workspace_id: None,
            backup_exported_at: None,
            pre_restore_backup: None,
            error: Some(error),
        },
    };

    if let Err(error) = write_json_atomically(&app_data_dir.join(V2_RESTORE_REPORT_FILE), &report) {
        eprintln!("cannot persist offline restore report: {error}");
    }
    if let Err(error) = std::fs::remove_file(&marker_path) {
        eprintln!("cannot clear offline restore marker: {error}");
    }
}

#[tauri::command]
async fn v2_create_offline_backup(
    database: tauri::State<'_, v2::OfflineDatabase>,
    destination: String,
) -> Result<v2::backup::BackupMetadata, String> {
    let destination = destination.trim();
    if destination.is_empty() {
        return Err("请选择备份保存位置".to_owned());
    }
    v2::backup::create_consistent_backup(database.pool(), Path::new(destination))
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_verify_offline_backup(
    package_path: String,
) -> Result<v2::backup::BackupMetadata, String> {
    let package_path = package_path.trim();
    if package_path.is_empty() {
        return Err("请选择备份包".to_owned());
    }
    v2::backup::verify_backup_package(Path::new(package_path))
        .await
        .map(|verified| verified.metadata)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_restore_offline_backup(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    package_path: String,
) -> Result<(), String> {
    let package_path = package_path.trim();
    if package_path.is_empty() {
        return Err("请选择备份包".to_owned());
    }
    let canonical_package =
        std::fs::canonicalize(package_path).map_err(|error| format!("无法定位备份包: {error}"))?;
    let verified = v2::backup::verify_backup_package(&canonical_package)
        .await
        .map_err(|error| error.to_string())?;
    let (workspace_id, source_instance_id) = database.source_identity().await?;
    if verified.metadata.source_workspace_id != workspace_id
        || verified.metadata.source_instance_id != source_instance_id
    {
        return Err("备份包不属于当前离线工作区，拒绝覆盖".to_owned());
    }
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    let marker_path = app_data_dir.join(V2_PENDING_RESTORE_FILE);
    if marker_path.exists() {
        return Err("已有待执行的恢复任务，请重新启动应用".to_owned());
    }
    write_json_atomically(
        &marker_path,
        &V2PendingRestore {
            package_path: canonical_package.to_string_lossy().into_owned(),
            requested_at: v2::sqlite::now_utc()?,
            expected_source_instance_id: source_instance_id,
            expected_source_workspace_id: workspace_id,
        },
    )?;
    app.request_restart();
    Ok(())
}

#[tauri::command]
fn v2_offline_restore_report(app: tauri::AppHandle) -> Result<Option<V2RestoreReport>, String> {
    let path = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join(V2_RESTORE_REPORT_FILE);
    if !path.exists() {
        return Ok(None);
    }
    read_json_file(&path).map(Some)
}

#[derive(serde::Serialize)]
struct V2NetworkStatus {
    configured: bool,
    base_url: Option<String>,
    authenticated: bool,
    tenant_id: Option<String>,
    user_id: Option<String>,
    session_expires_in_seconds: Option<i64>,
}

fn network_status_from_client(
    client: &v2::network_client::NetworkClient,
) -> Result<V2NetworkStatus, String> {
    let base_url = client.base_url().map_err(|error| error.to_string())?;
    let session = client.session().map_err(|error| error.to_string())?;
    Ok(V2NetworkStatus {
        configured: base_url.is_some(),
        base_url,
        authenticated: session.is_some(),
        tenant_id: session.as_ref().map(|value| value.tenant_id.to_string()),
        user_id: session.as_ref().map(|value| value.user_id.to_string()),
        session_expires_in_seconds: session.map(|value| value.session_ttl_seconds),
    })
}

#[tauri::command]
fn v2_network_status(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<V2NetworkStatus, String> {
    network_status_from_client(&client)
}

#[tauri::command]
fn v2_network_configure(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    base_url: String,
) -> Result<V2NetworkStatus, String> {
    client
        .configure(base_url)
        .map_err(|error| error.to_string())?;
    network_status_from_client(&client)
}

#[tauri::command]
async fn v2_network_login(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    base_url: String,
    tenant_id: String,
    login: String,
    password: String,
    device_id: Option<String>,
) -> Result<V2NetworkStatus, String> {
    let tenant_id = uuid::Uuid::parse_str(tenant_id.trim())
        .map_err(|error| format!("租户 ID 无效: {error}"))?;
    let device_id = device_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|error| format!("设备 ID 无效: {error}"))?
        .unwrap_or_else(uuid::Uuid::now_v7);
    client
        .configure(base_url)
        .map_err(|error| error.to_string())?;
    client
        .login(tenant_id, login, password, device_id)
        .await
        .map_err(|error| error.to_string())?;
    network_status_from_client(&client)
}

#[tauri::command]
async fn v2_network_refresh(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<V2NetworkStatus, String> {
    client.refresh().await.map_err(|error| error.to_string())?;
    network_status_from_client(&client)
}

#[tauri::command]
async fn v2_network_logout(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<V2NetworkStatus, String> {
    client.logout().await.map_err(|error| error.to_string())?;
    network_status_from_client(&client)
}

#[tauri::command]
async fn v2_network_list_tenant_users(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::identity_admin::ListTenantUsersRequest,
) -> Result<v2::identity_admin::ListTenantUsersResponse, String> {
    client
        .list_tenant_users(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_create_tenant_user(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::identity_admin::CreateTenantUserRequest,
) -> Result<v2::identity_admin::CreateTenantUserResponse, String> {
    client
        .create_tenant_user(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_disable_tenant_user(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::identity_admin::DisableTenantUserRequest,
) -> Result<v2::identity_admin::DisableTenantUserResponse, String> {
    client
        .disable_tenant_user(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_list_tenant_roles(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<Vec<v2::identity_admin::TenantRoleSummary>, String> {
    client
        .list_tenant_roles()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_replace_membership_roles(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::identity_admin::ReplaceMembershipRolesRequest,
) -> Result<v2::identity_admin::MembershipPermissionsResponse, String> {
    client
        .replace_membership_roles(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_membership_permissions(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::identity_admin::MembershipPermissionsRequest,
) -> Result<v2::identity_admin::MembershipPermissionsResponse, String> {
    client
        .membership_effective_permissions(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_post_receipt(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network::NetworkPostReceiptRequest,
) -> Result<v2::application::PostReceiptResponse, String> {
    client
        .post_receipt(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_list_reference_catalog(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<v2::application::ReferenceCatalog, String> {
    client
        .list_reference_catalog()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_create_catalog_product(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::application::CreateCatalogProductRequest,
) -> Result<v2::application::CatalogProduct, String> {
    client
        .create_catalog_product(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_save_catalog_product(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::application::SaveCatalogProductRequest,
) -> Result<v2::application::CatalogProduct, String> {
    client
        .save_catalog_product(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_create_catalog_party(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::application::CreateCatalogPartyRequest,
) -> Result<v2::application::CatalogParty, String> {
    client
        .create_catalog_party(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_save_catalog_party(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::application::SaveCatalogPartyRequest,
) -> Result<v2::application::CatalogParty, String> {
    client
        .save_catalog_party(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_list_warehouses(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<Vec<v2::network::NetworkWarehouse>, String> {
    client
        .list_warehouses()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_complete_inspection(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkCompleteInspectionRequest,
) -> Result<v2::application::CompleteInspectionResponse, String> {
    client
        .complete_quality_inspection(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_list_quality_labels(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
) -> Result<Vec<v2::application::QualityLabel>, String> {
    client
        .list_quality_labels()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_save_quality_label(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::application::SaveQualityLabelRequest,
) -> Result<v2::application::QualityLabel, String> {
    client
        .save_quality_label(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_list_inventory(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    query: v2::application::InventoryListQuery,
) -> Result<v2::application::InventoryListResponse, String> {
    client
        .list_inventory(&query)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_inventory_trace(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    barcode: String,
) -> Result<v2::traceability::InventoryTrace, String> {
    client
        .inventory_trace(&barcode)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_inventory_barcode_exists(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    barcode: String,
) -> Result<v2::traceability::InventoryBarcodeExistsResponse, String> {
    client
        .inventory_barcode_exists(&barcode)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_get_dashboard(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    query: v2::application::InventorySummaryQuery,
) -> Result<v2::application::InventorySummaryResponse, String> {
    client
        .dashboard(&query)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_create_outbound_order(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkCreateOutboundOrderRequest,
) -> Result<v2::outbound::CreateOutboundOrderResponse, String> {
    client
        .create_outbound_order(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_rename_outbound_order(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkRenameOutboundOrderRequest,
) -> Result<v2::outbound::RenameOutboundOrderResponse, String> {
    client
        .rename_outbound_order(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_allocate_outbound_order(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkAllocateOutboundRequest,
) -> Result<v2::outbound::AllocateOutboundResponse, String> {
    client
        .allocate_outbound_order(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_ship_outbound_order(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkShipOutboundRequest,
) -> Result<v2::outbound::ShipOutboundResponse, String> {
    client
        .ship_outbound_order(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_confirm_outbound_delivery(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkConfirmOutboundDeliveryRequest,
) -> Result<v2::outbound::ConfirmOutboundDeliveryResponse, String> {
    client
        .confirm_outbound_delivery(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_return_outbound_shipment(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::network_ops::NetworkReturnOutboundShipmentRequest,
) -> Result<v2::outbound::ReturnOutboundShipmentResponse, String> {
    client
        .return_outbound_shipment(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_complete_inspection(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::CompleteInspectionRequest,
) -> Result<v2::application::CompleteInspectionResponse, String> {
    activation::require_activated(&app)?;
    database
        .complete_inspection(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_list_quality_labels(
    database: tauri::State<'_, v2::OfflineDatabase>,
) -> Result<Vec<v2::application::QualityLabel>, String> {
    database
        .list_quality_labels()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_save_quality_label(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::application::SaveQualityLabelRequest,
) -> Result<v2::application::QualityLabel, String> {
    activation::require_activated(&app)?;
    database
        .save_quality_label(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_list_inventory(
    database: tauri::State<'_, v2::OfflineDatabase>,
    query: v2::application::InventoryListQuery,
) -> Result<v2::application::InventoryListResponse, String> {
    database
        .list_inventory(query)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_get_dashboard(
    database: tauri::State<'_, v2::OfflineDatabase>,
    query: v2::application::InventorySummaryQuery,
) -> Result<v2::application::InventorySummaryResponse, String> {
    database
        .inventory_summary(query)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_inventory_trace(
    database: tauri::State<'_, v2::OfflineDatabase>,
    barcode: String,
) -> Result<v2::traceability::InventoryTrace, String> {
    database.inventory_trace(&barcode).await
}

#[tauri::command]
async fn v2_inventory_barcode_exists(
    database: tauri::State<'_, v2::OfflineDatabase>,
    barcode: String,
) -> Result<v2::traceability::InventoryBarcodeExistsResponse, String> {
    database.inventory_barcode_exists(&barcode).await
}

#[tauri::command]
async fn v2_create_outbound_order(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::outbound::CreateOutboundOrderRequest,
) -> Result<v2::outbound::CreateOutboundOrderResponse, String> {
    activation::require_activated(&app)?;
    database
        .create_outbound_order(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_rename_outbound_order(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::outbound::RenameOutboundOrderRequest,
) -> Result<v2::outbound::RenameOutboundOrderResponse, String> {
    activation::require_activated(&app)?;
    database
        .rename_outbound_order(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_allocate_outbound_order(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::outbound::AllocateOutboundRequest,
) -> Result<v2::outbound::AllocateOutboundResponse, String> {
    activation::require_activated(&app)?;
    database
        .allocate_outbound_order(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_ship_outbound_order(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::outbound::ShipOutboundRequest,
) -> Result<v2::outbound::ShipOutboundResponse, String> {
    activation::require_activated(&app)?;
    database
        .ship_outbound_order(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_confirm_outbound_delivery(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::outbound::ConfirmOutboundDeliveryRequest,
) -> Result<v2::outbound::ConfirmOutboundDeliveryResponse, String> {
    activation::require_activated(&app)?;
    database
        .confirm_outbound_delivery(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_return_outbound_shipment(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::outbound::ReturnOutboundShipmentRequest,
) -> Result<v2::outbound::ReturnOutboundShipmentResponse, String> {
    activation::require_activated(&app)?;
    database
        .return_outbound_shipment(input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_get_outbound_order(
    database: tauri::State<'_, v2::OfflineDatabase>,
    order_id: String,
) -> Result<v2::outbound::OutboundOrderDetails, String> {
    database
        .outbound_order_details(&order_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_list_receipt_records(
    database: tauri::State<'_, v2::OfflineDatabase>,
    query: v2::records::RecordSearchQuery,
) -> Result<Vec<v2::records::ReceiptRecord>, String> {
    database.list_receipt_records(query).await
}

#[tauri::command]
async fn v2_list_outbound_order_records(
    database: tauri::State<'_, v2::OfflineDatabase>,
    query: v2::records::RecordSearchQuery,
) -> Result<Vec<v2::records::OutboundOrderRecord>, String> {
    database.list_outbound_order_records(query).await
}

#[tauri::command]
async fn v2_receipt_document(
    database: tauri::State<'_, v2::OfflineDatabase>,
    receipt_id: String,
) -> Result<v2::records::ReceiptDocument, String> {
    database.receipt_document(&receipt_id).await
}

#[tauri::command]
async fn v2_outbound_order_document(
    database: tauri::State<'_, v2::OfflineDatabase>,
    order_id: String,
) -> Result<v2::records::OutboundOrderDocument, String> {
    database.outbound_order_document(&order_id).await
}

#[tauri::command]
async fn v2_void_receipt_document(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::voiding::VoidDocumentRequest,
) -> Result<v2::voiding::VoidDocumentResponse, String> {
    activation::require_activated(&app)?;
    database.void_receipt_document(input).await
}

#[tauri::command]
async fn v2_void_outbound_order_document(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::voiding::VoidDocumentRequest,
) -> Result<v2::voiding::VoidDocumentResponse, String> {
    activation::require_activated(&app)?;
    database.void_outbound_order_document(input).await
}

#[tauri::command]
async fn v2_copy_receipt_document_sns(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::voiding::CopyDocumentSnRequest,
) -> Result<v2::voiding::CopyDocumentSnResponse, String> {
    activation::require_activated(&app)?;
    database.copy_receipt_document_sns(input).await
}

#[tauri::command]
async fn v2_copy_outbound_order_document_sns(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::voiding::CopyDocumentSnRequest,
) -> Result<v2::voiding::CopyDocumentSnResponse, String> {
    activation::require_activated(&app)?;
    database.copy_outbound_order_document_sns(input).await
}

#[tauri::command]
async fn v2_change_operation_password(
    app: tauri::AppHandle,
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: v2::voiding::ChangeOperationPasswordRequest,
) -> Result<(), String> {
    activation::require_activated(&app)?;
    database.change_operation_password(input).await
}

#[tauri::command]
async fn v2_lookup_return_candidate(
    database: tauri::State<'_, v2::OfflineDatabase>,
    barcode: String,
) -> Result<v2::records::ReturnCandidate, String> {
    database.lookup_return_candidate(&barcode).await
}

#[tauri::command]
async fn v2_export_receipt_document(
    database: tauri::State<'_, v2::OfflineDatabase>,
    receipt_id: String,
    path: String,
) -> Result<(), String> {
    let document = database.receipt_document(&receipt_id).await?;
    v2::records::write_receipt_workbook(path, &document)
}

#[tauri::command]
async fn v2_export_outbound_order_document(
    database: tauri::State<'_, v2::OfflineDatabase>,
    order_id: String,
    path: String,
    supplier_password: Option<String>,
) -> Result<(), String> {
    let document = if let Some(password) = &supplier_password {
        database
            .outbound_documents_with_suppliers(std::slice::from_ref(&order_id), password)
            .await?
            .pop()
            .ok_or_else(|| "未找到要导出的出库订单".to_owned())?
    } else {
        database.outbound_order_document(&order_id).await?
    };
    v2::records::write_outbound_workbook(path, &document, supplier_password.is_some())
}

fn validate_document_export_selections(
    documents: Vec<v2::records::DocumentExportSelection>,
) -> Result<Vec<v2::records::DocumentExportSelection>, String> {
    if documents.is_empty() {
        return Err("请至少选择一张要导出的单据".to_owned());
    }
    if documents.len() > 200 {
        return Err("单次最多批量导出 200 张单据".to_owned());
    }
    let mut seen = std::collections::HashSet::new();
    let mut normalized = Vec::with_capacity(documents.len());
    for mut document in documents {
        document.document_id = document.document_id.trim().to_owned();
        document.document_no = document.document_no.trim().to_owned();
        if document.document_id.is_empty() || document.document_no.is_empty() {
            return Err("批量导出包含无效的单据编号".to_owned());
        }
        if !seen.insert(document.document_id.clone()) {
            return Err(format!("单据 {} 被重复选择", document.document_no));
        }
        normalized.push(document);
    }
    Ok(normalized)
}

#[tauri::command]
async fn v2_export_receipt_documents(
    database: tauri::State<'_, v2::OfflineDatabase>,
    documents: Vec<v2::records::DocumentExportSelection>,
    path: String,
) -> Result<v2::records::BatchDocumentExportResult, String> {
    let selections = validate_document_export_selections(documents)?;
    let mut loaded = Vec::with_capacity(selections.len());
    for selection in selections {
        loaded.push(
            database
                .receipt_document(&selection.document_id)
                .await
                .map_err(|error| format!("读取收货单 {} 失败：{error}", selection.document_no))?,
        );
    }
    v2::records::write_receipt_batch_workbook(path, &loaded)
}

#[tauri::command]
async fn v2_export_outbound_order_documents(
    database: tauri::State<'_, v2::OfflineDatabase>,
    documents: Vec<v2::records::DocumentExportSelection>,
    path: String,
    supplier_password: Option<String>,
    include_after_sales: bool,
) -> Result<v2::records::BatchDocumentExportResult, String> {
    let selections = validate_document_export_selections(documents)?;
    let loaded = if let Some(password) = &supplier_password {
        let order_ids = selections
            .into_iter()
            .map(|selection| selection.document_id)
            .collect::<Vec<_>>();
        database
            .outbound_documents_with_suppliers(&order_ids, password)
            .await?
    } else {
        let mut loaded = Vec::with_capacity(selections.len());
        for selection in selections {
            loaded.push(
                database
                    .outbound_order_document(&selection.document_id)
                    .await
                    .map_err(|error| {
                        format!("读取出库订单 {} 失败：{error}", selection.document_no)
                    })?,
            );
        }
        loaded
    };
    v2::records::write_outbound_batch_workbook(
        path,
        &loaded,
        include_after_sales,
        supplier_password.is_some(),
    )
}

#[tauri::command]
async fn v2_network_list_receipt_records(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    query: v2::records::RecordSearchQuery,
) -> Result<Vec<v2::records::ReceiptRecord>, String> {
    client
        .list_receipt_records(&query)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_list_outbound_order_records(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    query: v2::records::RecordSearchQuery,
) -> Result<Vec<v2::records::OutboundOrderRecord>, String> {
    client
        .list_outbound_order_records(&query)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_receipt_document(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    receipt_id: String,
) -> Result<v2::records::ReceiptDocument, String> {
    client
        .receipt_document(&receipt_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_outbound_order_document(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    order_id: String,
) -> Result<v2::records::OutboundOrderDocument, String> {
    client
        .outbound_order_document(&order_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_void_receipt_document(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::voiding::VoidDocumentRequest,
) -> Result<v2::voiding::VoidDocumentResponse, String> {
    client
        .void_receipt_document(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_void_outbound_order_document(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::voiding::VoidDocumentRequest,
) -> Result<v2::voiding::VoidDocumentResponse, String> {
    client
        .void_outbound_order_document(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_copy_receipt_document_sns(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::voiding::CopyDocumentSnRequest,
) -> Result<v2::voiding::CopyDocumentSnResponse, String> {
    client
        .copy_receipt_document_sns(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_copy_outbound_order_document_sns(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: v2::voiding::CopyDocumentSnRequest,
) -> Result<v2::voiding::CopyDocumentSnResponse, String> {
    client
        .copy_outbound_order_document_sns(&input)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_lookup_return_candidate(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    barcode: String,
) -> Result<v2::records::ReturnCandidate, String> {
    client
        .lookup_return_candidate(&barcode)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn v2_network_export_receipt_document(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    receipt_id: String,
    path: String,
) -> Result<(), String> {
    let document = client
        .receipt_document(&receipt_id)
        .await
        .map_err(|error| error.to_string())?;
    v2::records::write_receipt_workbook(path, &document)
}

#[tauri::command]
async fn v2_network_export_outbound_order_document(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    order_id: String,
    path: String,
    supplier_password: Option<String>,
) -> Result<(), String> {
    let document = if let Some(password) = &supplier_password {
        client
            .outbound_documents_with_suppliers(std::slice::from_ref(&order_id), password)
            .await
            .map_err(|error| error.to_string())?
            .pop()
            .ok_or_else(|| "未找到要导出的出库订单".to_owned())?
    } else {
        client
            .outbound_order_document(&order_id)
            .await
            .map_err(|error| error.to_string())?
    };
    v2::records::write_outbound_workbook(path, &document, supplier_password.is_some())
}

#[tauri::command]
async fn v2_network_export_receipt_documents(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    documents: Vec<v2::records::DocumentExportSelection>,
    path: String,
) -> Result<v2::records::BatchDocumentExportResult, String> {
    let selections = validate_document_export_selections(documents)?;
    let mut loaded = Vec::with_capacity(selections.len());
    for selection in selections {
        loaded.push(
            client
                .receipt_document(&selection.document_id)
                .await
                .map_err(|error| format!("读取收货单 {} 失败：{error}", selection.document_no))?,
        );
    }
    v2::records::write_receipt_batch_workbook(path, &loaded)
}

#[tauri::command]
async fn v2_network_export_outbound_order_documents(
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    documents: Vec<v2::records::DocumentExportSelection>,
    path: String,
    supplier_password: Option<String>,
    include_after_sales: bool,
) -> Result<v2::records::BatchDocumentExportResult, String> {
    let selections = validate_document_export_selections(documents)?;
    let loaded = if let Some(password) = &supplier_password {
        let order_ids = selections
            .into_iter()
            .map(|selection| selection.document_id)
            .collect::<Vec<_>>();
        client
            .outbound_documents_with_suppliers(&order_ids, password)
            .await
            .map_err(|error| error.to_string())?
    } else {
        let mut loaded = Vec::with_capacity(selections.len());
        for selection in selections {
            loaded.push(
                client
                    .outbound_order_document(&selection.document_id)
                    .await
                    .map_err(|error| {
                        format!("读取出库订单 {} 失败：{error}", selection.document_no)
                    })?,
            );
        }
        loaded
    };
    v2::records::write_outbound_batch_workbook(
        path,
        &loaded,
        include_after_sales,
        supplier_password.is_some(),
    )
}

#[derive(serde::Deserialize)]
struct V2UpgradeExportInput {
    destination: String,
    export_id: String,
    exported_at: String,
}

#[derive(serde::Serialize)]
struct V2UpgradeExportOutput {
    path: String,
    export_id: String,
    checksum: String,
}

#[derive(serde::Deserialize)]
struct V2UpgradeOnlineInput {
    package_path: String,
    target_workspace_id: String,
}

#[derive(serde::Serialize)]
struct V2UpgradeOnlineOutput {
    import: v2::upgrade::NetworkUpgradeImportResponse,
    local_archived: bool,
}

#[tauri::command]
async fn v2_export_upgrade_package(
    database: tauri::State<'_, v2::OfflineDatabase>,
    input: V2UpgradeExportInput,
) -> Result<V2UpgradeExportOutput, String> {
    let package = v2::upgrade::OfflineUpgradeExporter::new(database.pool())
        .export(
            std::path::Path::new(&input.destination),
            v2::upgrade::ExportRequest {
                export_id: input.export_id.clone(),
                workspace_id: database.workspace_id().to_owned(),
                exported_at: input.exported_at,
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(V2UpgradeExportOutput {
        path: package.path.to_string_lossy().into_owned(),
        export_id: package.manifest.export_id,
        checksum: package.package_checksum,
    })
}

#[tauri::command]
async fn v2_upgrade_offline_to_network(
    database: tauri::State<'_, v2::OfflineDatabase>,
    client: tauri::State<'_, v2::network_client::NetworkClient>,
    input: V2UpgradeOnlineInput,
) -> Result<V2UpgradeOnlineOutput, String> {
    let package_path = std::path::Path::new(input.package_path.trim());
    let package = v2::upgrade::validate_package(package_path)
        .map_err(|error| format!("升级包校验失败: {error}"))?;
    database
        .verify_upgrade_source(
            &package.manifest.source.workspace_id,
            &package.manifest.source.instance_id,
        )
        .await?;
    let target_workspace_id = uuid::Uuid::parse_str(input.target_workspace_id.trim())
        .map_err(|error| format!("目标工作区 ID 无效: {error}"))?;
    let request = v2::upgrade::build_network_upgrade_request(&package, target_workspace_id)
        .map_err(|error| format!("无法读取升级包: {error}"))?;
    let expected_export_id = package.manifest.export_id.clone();
    let expected_migration_id = package.manifest.migration_id.clone();
    let expected_checksum = package.package_checksum.clone();
    let response = client
        .import_upgrade_package(&request)
        .await
        .map_err(|error| error.to_string())?;
    if response.export_id != expected_export_id
        || response.migration_id != expected_migration_id
        || response.checksum != expected_checksum
    {
        return Err("服务器升级确认与本地包身份不一致，离线库保持可写".to_owned());
    }
    database
        .archive_after_network_import(&response, target_workspace_id)
        .await?;
    Ok(V2UpgradeOnlineOutput {
        import: response,
        local_archived: true,
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mixer_handle = DeviceSinkBuilder::open_default_sink().ok();

    tauri::Builder::default()
        .manage(AppState {
            data: Mutex::new(AppData::default()),
            mixer_handle,
        })
        .setup(|app| {
            let app_data_dir = app.path().app_data_dir()?;
            let database_path = app_data_dir.join("inventory-v2.sqlite3");
            tauri::async_runtime::block_on(apply_pending_v2_restore(&app_data_dir, &database_path));
            let database =
                tauri::async_runtime::block_on(v2::OfflineDatabase::open(&database_path))
                    .map_err(std::io::Error::other)?;
            app.manage(database);
            app.manage(v2::network_client::NetworkClient::default());
            Ok(())
        })
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_fs::init())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                let dirty = state.data.lock().unwrap().is_dirty;
                if dirty {
                    api.prevent_close();
                    window
                        .dialog()
                        .message(
                            "您有新录入但未导出的数据，确定要退出吗？\n退出后未导出的数据将丢失。",
                        )
                        .title("保存提醒")
                        .buttons(MessageDialogButtons::OkCancelCustom(
                            "退出而不保存".to_string(),
                            "返回保存".to_string(),
                        ))
                        .show(move |res| {
                            if res {
                                std::process::exit(0);
                            }
                        });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_activation_status,
            activate_license,
            deactivate_license,
            check_shipment,
            check_return,
            lookup_return,
            commit_shipment_batch,
            commit_return_batch,
            get_summary,
            get_excel_columns,
            import_data,
            has_unsaved_changes,
            create_new_workbook,
            export_data,
            export_total_quantity_table,
            export_recipient_list,
            export_customer_statement,
            export_customer_statements_to_dir,
            v2_post_receipt,
            v2_list_reference_catalog,
            v2_create_catalog_product,
            v2_save_catalog_product,
            v2_create_catalog_party,
            v2_save_catalog_party,
            v2::spreadsheet_workflow::v2_trace_spreadsheet,
            v2::spreadsheet_workflow::v2_network_trace_spreadsheet,
            v2::spreadsheet_workflow::v2_export_spreadsheet_trace,
            v2::spreadsheet_workflow::v2_network_export_spreadsheet_trace,
            v2_inspect_legacy_workbook,
            v2_preview_legacy_excel,
            v2_commit_legacy_excel,
            v2_complete_inspection,
            v2_list_quality_labels,
            v2_save_quality_label,
            v2_list_inventory,
            v2_inventory_barcode_exists,
            v2_inventory_trace,
            v2_get_dashboard,
            v2_create_outbound_order,
            v2_rename_outbound_order,
            v2_allocate_outbound_order,
            v2_ship_outbound_order,
            v2_confirm_outbound_delivery,
            v2_return_outbound_shipment,
            v2_get_outbound_order,
            v2_list_receipt_records,
            v2_list_outbound_order_records,
            v2_receipt_document,
            v2_outbound_order_document,
            v2_void_receipt_document,
            v2_void_outbound_order_document,
            v2_copy_receipt_document_sns,
            v2_copy_outbound_order_document_sns,
            v2_change_operation_password,
            v2_lookup_return_candidate,
            v2_export_receipt_document,
            v2_export_outbound_order_document,
            v2_export_receipt_documents,
            v2_export_outbound_order_documents,
            v2_create_offline_backup,
            v2_verify_offline_backup,
            v2_restore_offline_backup,
            v2_offline_restore_report,
            v2_export_upgrade_package,
            v2_upgrade_offline_to_network,
            v2_network_status,
            v2_network_configure,
            v2_network_login,
            v2_network_refresh,
            v2_network_logout,
            v2_network_list_tenant_users,
            v2_network_create_tenant_user,
            v2_network_disable_tenant_user,
            v2_network_list_tenant_roles,
            v2_network_replace_membership_roles,
            v2_network_membership_permissions,
            v2_network_post_receipt,
            v2_network_list_reference_catalog,
            v2_network_create_catalog_product,
            v2_network_save_catalog_product,
            v2_network_create_catalog_party,
            v2_network_save_catalog_party,
            v2_network_list_warehouses,
            v2_network_complete_inspection,
            v2_network_list_quality_labels,
            v2_network_save_quality_label,
            v2_network_list_inventory,
            v2_network_inventory_barcode_exists,
            v2_network_inventory_trace,
            v2_network_get_dashboard,
            v2_network_create_outbound_order,
            v2_network_rename_outbound_order,
            v2_network_allocate_outbound_order,
            v2_network_ship_outbound_order,
            v2_network_confirm_outbound_delivery,
            v2_network_return_outbound_shipment,
            v2_network_list_receipt_records,
            v2_network_list_outbound_order_records,
            v2_network_receipt_document,
            v2_network_outbound_order_document,
            v2_network_void_receipt_document,
            v2_network_void_outbound_order_document,
            v2_network_copy_receipt_document_sns,
            v2_network_copy_outbound_order_document_sns,
            v2_network_lookup_return_candidate,
            v2_network_export_receipt_document,
            v2_network_export_outbound_order_document,
            v2_network_export_receipt_documents,
            v2_network_export_outbound_order_documents,
            play_beep
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shipment(customer: &str, shipment_time: &str) -> ShipmentRecord {
        ShipmentRecord {
            customer: customer.to_string(),
            shipment_time: shipment_time.to_string(),
        }
    }

    #[test]
    fn recipient_shipment_rows_excludes_returned_products() {
        let mut data = AppData::default();
        data.shipments
            .insert("SHIP-2".to_string(), shipment("客户A", "2026-06-02"));
        data.shipments
            .insert("SHIP-1".to_string(), shipment("客户A", "2026-06-01"));
        data.shipments
            .insert("RETURNED".to_string(), shipment("客户A", "2026-06-03"));
        data.returns
            .insert("RETURNED".to_string(), "2026-06-04".to_string());

        let rows = recipient_shipment_rows(&data);
        let barcodes: Vec<_> = rows.iter().map(|row| row.barcode.as_str()).collect();

        assert_eq!(barcodes, ["SHIP-1", "SHIP-2"]);
    }

    #[test]
    fn normalize_record_time_preserves_seconds() {
        assert_eq!(
            normalize_record_time("2026-07-01T09:08:07"),
            "2026-07-01 09:08:07"
        );
        assert_eq!(
            normalize_record_time("2026-07-01 09:08"),
            "2026-07-01 09:08:00"
        );
        assert_eq!(normalize_record_time("2026-07-01"), "2026-07-01 00:00:00");
    }

    #[test]
    fn excel_datetime_cells_import_with_seconds() {
        let cell = Data::DateTime(calamine::ExcelDateTime::new(
            45943.541,
            calamine::ExcelDateTimeType::DateTime,
            false,
        ));

        assert_eq!(cell_to_time_text(&cell), "2025-10-13 12:59:02");
    }
}
