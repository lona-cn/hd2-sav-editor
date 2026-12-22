//! Versioned, fixed-width equipment identifiers; no serialized save or user metadata.
use super::state::{player_usable, slot_accepts, AppState, TargetSlot};
use loadout_domain::{Catalog, ItemType, LoadoutIntent, SlotIntent};
use sha2::{Digest, Sha256};

fn checked(payload: &str) -> String {
    let digest = Sha256::digest(payload.as_bytes());
    format!(
        "{payload}:{:02X}{:02X}{:02X}{:02X}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

pub fn encode(intent: &LoadoutIntent) -> Result<String, &'static str> {
    fn slot(s: &SlotIntent) -> Result<String, &'static str> {
        let SlotIntent::Set { item } = s else {
            return Ok("-".into());
        };
        let kind = match item.item_type {
            ItemType::Armor => 'A',
            ItemType::Helmet => 'H',
            _ => return Err("只能分享护甲和头盔"),
        };
        Ok(format!("{kind}{:08X}", item.id_u32))
    }
    Ok(checked(&format!(
        "HD2:1:{}:{}",
        slot(&intent.head)?,
        slot(&intent.body)?
    )))
}

pub fn decode(code: &str, catalog: &Catalog) -> Result<LoadoutIntent, &'static str> {
    let code = code.trim();
    if !code.is_ascii() || code.len() > 34 {
        return Err("分享码格式错误");
    }
    let (payload, _) = code.rsplit_once(':').ok_or("请先复制完整的配装分享码")?;
    let mut parts = payload.split(':');
    if parts.next() != Some("HD2") {
        return Err("不是双甲分享码");
    }
    if parts.next() != Some("1") {
        return Err("不支持此分享码版本");
    }
    if checked(payload) != code {
        return Err("分享码已损坏，请重新复制");
    }
    let mut slot = |target| {
        let field = parts.next().ok_or("分享码不完整，请重新复制")?;
        if field == "-" {
            return Ok(SlotIntent::Keep);
        }
        if field.len() != 9 || !field[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("装备 ID 格式错误");
        }
        let kind = match &field[..1] {
            "A" => ItemType::Armor,
            "H" => ItemType::Helmet,
            _ => return Err("未知装备类型"),
        };
        if !slot_accepts(target, kind) {
            return Err("身体不能装备头盔");
        }
        let id = u32::from_str_radix(&field[1..], 16).map_err(|_| "装备 ID 无效")?;
        let item = catalog
            .get_typed(id, kind)
            .filter(|item| player_usable(item))
            .ok_or("分享码中的装备在装备库中不可用")?;
        Ok(SlotIntent::Set {
            item: AppState::item_ref(item),
        })
    };
    let head = slot(TargetSlot::Head)?;
    let body = slot(TargetSlot::Body)?;
    if parts.next().is_some() || (head.target_id().is_none() && body.target_id().is_none()) {
        return Err("分享码未指定有效配装");
    }
    Ok(LoadoutIntent { head, body })
}

#[test]
fn issue_17_rejects_invalid_codes() {
    for payload in [
        "HD2:2:-:-",
        "HD2:1:-:H00000001",
        "HD2:1:A12345678:-",
        "HD2:1:-:-",
    ] {
        assert!(decode(&checked(payload), &Catalog::default()).is_err());
    }
    assert_eq!(
        decode("HD2:1:AD3461392:-:00000000", &Catalog::default()).unwrap_err(),
        "分享码已损坏，请重新复制"
    );
}
