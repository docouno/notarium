//! Schema metadata for versioned export shadow pre-images captured by baseline triggers.

pub(crate) struct Versioned {
    pub table: &'static str,
    pub kind: &'static str,
    pub key: &'static str,
    pub values: &'static [&'static str],
}

pub(crate) const VERSIONED: &[Versioned] = &[
    Versioned {
        table: "folder_heads",
        kind: "folder",
        key: "folder_id",
        values: &["parent_folder_id", "is_root", "slug", "lifecycle_state"],
    },
    Versioned {
        table: "note_heads",
        kind: "note",
        key: "note_id",
        values: &[
            "parent_folder_id",
            "slug",
            "doc_class",
            "content_blake3",
            "lifecycle_state",
        ],
    },
    Versioned {
        table: "chat_threads",
        kind: "thread",
        key: "thread_id",
        values: &[
            "owner_id",
            "kind",
            "title",
            "project_folder_id",
            "ext_space_tainted_mask",
            "head_leaf_seq",
            "next_entry_seq",
        ],
    },
];

impl Versioned {
    pub(crate) fn payload(&self, row: &str, pg: bool) -> String {
        // Keep title in the UPDATE trigger's column list but store it verbatim.
        // Escaping it in JSON could expand a revision-sized title sixfold.
        let value_expr = self
            .values
            .iter()
            .filter_map(|&name| match name {
                "title" => None,
                "content_blake3" if pg => Some(format!("encode({row}.content_blake3,'hex')")),
                "content_blake3" => Some(format!(
                    "CASE WHEN {row}.content_blake3 IS NULL THEN NULL ELSE lower(hex({row}.content_blake3)) END"
                )),
                _ => Some(format!("{row}.{name}")),
            })
            .collect::<Vec<_>>()
            .join(",");
        if pg {
            format!("CAST(json_build_array({value_expr}) AS TEXT)")
        } else {
            format!("json_array({value_expr})")
        }
    }
}
