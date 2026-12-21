//! Layout recognition. A valid checksum is not permission to write.

use crate::container::BLOCK_SIZE;
use crate::LengthMismatch;

/// A payload layout whose equipment offsets have been verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutId {
    Observed0106,
    Observed0107,
}

impl LayoutId {
    /// Recognize an exact header and logical-length pair, never either alone.
    pub fn recognize(payload: &[u8]) -> Option<Self> {
        let layout = Self::match_signature(payload)?;
        let expected = layout.known_length();
        (payload.len() == expected && payload.get(8..12)? == (expected as u32).to_le_bytes())
            .then_some(layout)
    }

    /// A candidate with only a length-header deviation. The caller must check both
    /// checksums and use the outer extent, never the untrusted inner value.
    pub(crate) fn recognize_length_compatibility(payload: &[u8], stored: u32) -> Option<Self> {
        let layout = Self::match_signature(payload)?;
        let known = layout.known_length();
        // Keep the entire known body intact. The only tolerated difference is
        // counting some of that layout's existing terminal padding as body.
        if stored as usize != known
            || payload.len() <= known
            || payload.len().div_ceil(BLOCK_SIZE) != known.div_ceil(BLOCK_SIZE)
            || payload[known..].iter().any(|&byte| byte != 0)
        {
            return None;
        }
        Some(layout)
    }

    fn known_length(self) -> usize {
        match self {
            Self::Observed0106 => 572_088,
            Self::Observed0107 => 572_092,
        }
    }

    fn match_signature(payload: &[u8]) -> Option<Self> {
        match payload.get(..8)? {
            [0x06, 0x01, 0x00, 0x00, 0x3E, 0xEA, 0xCE, 0xA6] => Some(Self::Observed0106),
            [0x07, 0x01, 0x00, 0x00, 0xB6, 0x87, 0xE3, 0x57] => Some(Self::Observed0107),
            _ => None,
        }
    }
}

/// Payload offsets established by controlled in-game tests.
pub mod fields {
    use crate::container::PayloadOffset;

    /// Equipped head slot. Accepts both Helmet and Armor IDs — that is the point.
    pub const HEAD: PayloadOffset = PayloadOffset(0x0121);
    /// Equipped cape slot. Displayed read-only in P0.
    pub const CAPE: PayloadOffset = PayloadOffset(0x0125);
    /// Equipped body armor slot.
    pub const BODY: PayloadOffset = PayloadOffset(0x0129);
}

/// Whether the decoded image may be written by the known-field editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutSupport {
    /// Length, header and both checksums match a verified layout.
    KnownWritable,
    /// Both checksums pass and the known signature and extent support armor-only edits.
    CompatibleWritable {
        layout: LayoutId,
        mismatch: LengthMismatch,
    },
    /// Decoded and checksum-valid, but field offsets are not verified here.
    DecodedReadOnly { reason: String },
}

impl LayoutSupport {
    /// Player-facing status word. Never claims more than the checks show.
    pub fn status_label(&self) -> &'static str {
        match self {
            LayoutSupport::KnownWritable => "文件校验通过（可写入）",
            LayoutSupport::CompatibleWritable { .. } => "存档长度不一致（可兼容编辑）",
            LayoutSupport::DecodedReadOnly { .. } => "已读取，但布局未验证（只读）",
        }
    }

    /// Explanation shown in diagnostics.
    pub fn detail(&self) -> Option<&str> {
        match self {
            LayoutSupport::KnownWritable | LayoutSupport::CompatibleWritable { .. } => None,
            LayoutSupport::DecodedReadOnly { reason } => Some(reason),
        }
    }
}
