use super::auth::{reauthenticate_user_in_transaction, AuthError, LockoutPolicy};
use super::network::{
    NetworkResult, NetworkService, NetworkServiceError, PERMISSION_INVENTORY_READ,
};
use super::postgres::AuthorizedTransaction;
use super::sqlite::OfflineDatabase;
use super::voiding::{operation_password_service, verify_offline_password};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

pub const MAX_SUPPLIER_LOOKUP_BARCODES: usize = 50_000;
pub(crate) const LOOKUP_CHUNK_SIZE: usize = 500;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplierMatch {
    Matched(String),
    MissingSupplier,
    Ambiguous,
}

pub(crate) fn normalized_lookup_barcodes(barcodes: &[String]) -> Result<Vec<String>, String> {
    let mut result: Vec<_> = barcodes
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_uppercase)
        .collect();
    result.sort_unstable();
    result.dedup();
    if result.len() > MAX_SUPPLIER_LOOKUP_BARCODES {
        return Err(format!(
            "单次最多查询 {MAX_SUPPLIER_LOOKUP_BARCODES} 个不同 SN"
        ));
    }
    Ok(result)
}

// Both queries return at most two groups per barcode. The current inventory unit
// comes first. Historical units are used only if the barcode has no current unit.
fn record_matches(
    matches: &mut HashMap<String, SupplierMatch>,
    rows: Vec<(String, Option<String>, bool)>,
) {
    for (barcode, supplier, ambiguous) in rows {
        matches
            .entry(barcode)
            .or_insert_with(|| match (supplier, ambiguous) {
                (_, true) => SupplierMatch::Ambiguous,
                (Some(name), false) => SupplierMatch::Matched(name),
                (None, false) => SupplierMatch::MissingSupplier,
            });
    }
}

impl OfflineDatabase {
    pub async fn lookup_sn_suppliers(
        &self,
        barcodes: &[String],
        export_password: Option<&str>,
    ) -> Result<HashMap<String, SupplierMatch>, String> {
        let barcodes = normalized_lookup_barcodes(barcodes)?;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|error| error.to_string())?;
        if let Some(password) = export_password {
            verify_offline_password(&mut tx, &operation_password_service()?, password).await?;
        }
        let mut matches = HashMap::new();
        for chunk in barcodes.chunks(LOOKUP_CHUNK_SIZE) {
            let rows = sqlx::query_as(
                r#"SELECT iu.barcode, MAX(p.display_name),
                          COUNT(DISTINCT p.id) > 1 OR (COUNT(p.id) > 0 AND COUNT(p.id) < COUNT(*))
                     FROM inventory_units iu
                     JOIN inbound_receipt_lines rl ON rl.workspace_id=iu.workspace_id AND rl.id=iu.inbound_receipt_line_id
                     JOIN inbound_receipts r ON r.workspace_id=rl.workspace_id AND r.id=rl.receipt_id
                     LEFT JOIN business_parties p ON p.workspace_id=r.workspace_id AND p.id=r.supplier_party_id
                    WHERE iu.workspace_id=?1 AND iu.barcode IN (SELECT value FROM json_each(?2))
                    GROUP BY iu.barcode, (iu.inventory_status='voided')
                    ORDER BY (iu.inventory_status='voided')"#,
            ).bind(self.workspace_id()).bind(serde_json::to_string(chunk).map_err(|error| error.to_string())?)
                .fetch_all(&mut *tx).await.map_err(|error| format!("查询 SN 供应商失败：{error}"))?;
            record_matches(&mut matches, rows);
        }
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(matches)
    }
}

impl NetworkService {
    pub(crate) async fn authorize_supplier_lookup(
        &self,
        tenant_id: Uuid,
        session_token: &str,
        export_password: Option<&str>,
    ) -> NetworkResult<AuthorizedTransaction<'_>> {
        let mut authorized = self
            .database()
            .begin_authorized_request(tenant_id, session_token, PERMISSION_INVENTORY_READ)
            .await?;
        if let Some(password) = export_password {
            let user_id = authorized.session().identity.user_id;
            if let Err(error) = reauthenticate_user_in_transaction(
                authorized.sqlx_transaction(),
                self.password_service(),
                tenant_id,
                user_id,
                password,
                LockoutPolicy::default(),
            )
            .await
            {
                // Preserve lockout accounting for a failed confirmation.
                authorized.commit().await?;
                return Err(match error {
                    AuthError::InvalidCredentials | AuthError::LoginLocked => {
                        NetworkServiceError::PasswordConfirmationFailed
                    }
                    error => NetworkServiceError::Auth(error),
                });
            }
        }
        Ok(authorized)
    }

    pub async fn lookup_sn_suppliers_network(
        &self,
        tenant_id: Uuid,
        session_token: &str,
        barcodes: &[String],
        export_password: Option<&str>,
    ) -> NetworkResult<HashMap<String, SupplierMatch>> {
        if barcodes.len() > LOOKUP_CHUNK_SIZE {
            return Err(NetworkServiceError::Invalid("SN 查询批次过大".to_owned()));
        }
        let barcodes =
            normalized_lookup_barcodes(barcodes).map_err(NetworkServiceError::Invalid)?;
        let mut authorized = self
            .authorize_supplier_lookup(tenant_id, session_token, export_password)
            .await?;
        let rows = sqlx::query_as(
            r#"SELECT iu.barcode, MAX(p.display_name),
                      COUNT(DISTINCT p.id) > 1 OR (COUNT(p.id) > 0 AND COUNT(p.id) < COUNT(*))
                 FROM inventory_units iu
                 JOIN inbound_receipt_lines rl ON rl.tenant_id=iu.tenant_id AND rl.id=iu.inbound_receipt_line_id
                 JOIN inbound_receipts r ON r.tenant_id=rl.tenant_id AND r.id=rl.receipt_id
                 LEFT JOIN business_parties p ON p.tenant_id=r.tenant_id AND p.id=r.supplier_party_id
                WHERE iu.tenant_id=$1 AND iu.barcode=ANY($2)
                GROUP BY iu.barcode, (iu.inventory_status='voided')
                ORDER BY (iu.inventory_status='voided')"#,
        ).bind(tenant_id).bind(&barcodes).fetch_all(&mut **authorized.sqlx_transaction()).await?;
        let mut matches = HashMap::new();
        record_matches(&mut matches, rows);
        authorized.commit().await?;
        Ok(matches)
    }
}
