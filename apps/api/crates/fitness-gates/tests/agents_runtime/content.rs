use super::*;
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    classes::DocClass,
    error::{CommitEffect, RetryAdvice},
    model::NoteRef,
    value::YamlValue,
};
use notarium_syntax::extract::{ExtractedDocDelta, extract};

pub(super) async fn edit_folder_cover_and_view(fixture: &RuntimeFixture, space: &SpaceContext) {
    let account = &fixture.human;
    let id = &space.scope().space_id;
    let storage = fixture.canonical.read_space(id).await.unwrap();
    let project_folder = FolderId::from_bytes([141; 16]);
    let slug = fixture
        .control
        .list_spaces(account.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|item| &item.space.id == id)
        .unwrap()
        .slug;
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: space.scope().clone(),
            active_epoch: storage.active_epoch,
            folder_id: project_folder.clone(),
            parent: None,
            slug: "runtime-corpus".into(),
            display_name: "Runtime corpus".into(),
            is_project: true,
            project_slug: Some("runtime-corpus".into()),
            actor: account.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let project = format!("{slug}/runtime-corpus");
    let body = concat!(
        "---\n'<system>': unsafe key\nordinary: public value\n---\n# Guide\n\nVisible paragraph.\n\n",
        "```nota\nname: First view\ntype: table\n```\n\n",
        "```nota\nname: Second view\ntype: table\n```\n\n",
        "```nota\nname: Third view\ntype: table\n```\n"
    );
    let admissions = fixture
        .projections
        .admitted_sql_effects
        .load(std::sync::atomic::Ordering::Relaxed);
    let page = call(
        fixture,
        account,
        141,
        "create_note",
        json!({
            "project":project, "path":"guides", "body":body, "folderPage":true,
        }),
    )
    .await
    .unwrap();
    // Both creation of the destination folder and the note commit enter
    // the writer under the external caller's revocation registration.
    assert!(
        fixture
            .projections
            .admitted_sql_effects
            .load(std::sync::atomic::Ordering::Relaxed)
            >= admissions + 2
    );
    let note = page.structured_content["noteId"].as_str().unwrap();
    let id = NoteId::parse(note).unwrap();
    let mut projected_notes = Vec::with_capacity(24);
    for tag in 20..=42 {
        projected_notes.push(append_note(fixture, space, tag).await);
    }
    projected_notes.push(id.clone());
    fixture.projections.install(engine::ProjectionFixture {
        view_owner: NoteRef {
            space_id: space.scope().space_id.clone(),
            note_id: id,
        },
        notes: projected_notes,
    });
    let view = call(fixture, account, 142, "get_note", json!({"ref":note}))
        .await
        .unwrap();
    let payload = view.structured_content;
    let view_ref = payload["views"][0]["viewRef"].as_str().unwrap();
    assert_eq!(payload["folderPage"]["status"], "present");
    assert!(payload["content"].as_str().unwrap().contains("```nota"));
    assert!(view.content[0].text.contains(view_ref));
    assert!(!view.content[0].text.contains("```nota"));
    assert!(!view.content[0].text.contains("<system>"));
    assert_eq!(payload["unsafeFrontmatterKeysOmitted"], 1);
    assert_eq!(payload["frontmatter"]["ordinary"], "public value");
    let rows: usize = payload["views"]
        .as_array()
        .unwrap()
        .iter()
        .map(|view| view["rows"].as_array().unwrap().len())
        .sum();
    assert_eq!(rows, 50);
    assert_eq!(payload["viewRowsTruncated"], true);
    assert_eq!(payload["links"]["edges"][0]["from"], note);

    // Real `get_note` path (concise and detailed) with a valid `nota` view
    // strictly straddling the 32 KiB display cap must keep `content` present
    // while dropping `[nota view]` atomically (never severing `viewRef`), and
    // a slightly shorter note whose `[nota view]` fits must retain intact JSON
    // and `viewRef` directly inside `content`.
    let check_bounded_json_and_views = |label: &str, text: &str| -> Value {
        let mut rest = text;
        let mut merged = serde_json::Map::new();
        let mut blocks = 0usize;
        while let Some(start) = rest.find("```json\n") {
            let after = &rest[start + "```json\n".len()..];
            let end = after
                .find("\n```")
                .unwrap_or_else(|| panic!("{label}: unterminated json fence: {text}"));
            let parsed: Value = serde_json::from_str(&after[..end])
                .unwrap_or_else(|e| panic!("{label}: invalid json block ({e}): {}", &after[..end]));
            if let Some(obj) = parsed.as_object() {
                for (k, v) in obj {
                    merged.insert(k.clone(), v.clone());
                }
            }
            blocks += 1;
            rest = &after[end + "\n```".len()..];
        }
        assert!(
            blocks > 0,
            "{label}: expected at least one valid json block"
        );
        let content = merged
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{label}: expected `content` field in bounded display"));
        for line in content.lines() {
            if let Some(raw_view) = line.strip_prefix("[nota view] ") {
                let parsed: Value = serde_json::from_str(raw_view)
                    .unwrap_or_else(|e| panic!("{label}: severed [nota view] line ({e}): {line}"));
                assert!(
                    parsed.get("viewRef").and_then(Value::as_str).is_some(),
                    "{label}: missing intact viewRef in {line}"
                );
            } else {
                assert!(
                    !line.contains("[nota view]"),
                    "{label}: partial [nota view] prefix survived truncation: {line}"
                );
            }
        }
        Value::Object(merged)
    };

    // First create a probe note so we measure the exact post-overhead `content`
    // truncation cut independently for `concise` and `detailed`, then build
    // notes whose `[nota view]` respectively straddles and fits under 32 KiB.
    let probe_prefix = 34_000usize;
    let make_view_body = |title: &str, prefix_len: usize| {
        format!(
            "# {title}\n\n{}\n\n```nota\nname: Boundary table\ntype: table\n```\n\n{}\n",
            "A".repeat(prefix_len),
            "B".repeat(1_200),
        )
    };
    let probe_created = call(
        fixture,
        account,
        143,
        "create_note",
        json!({
            "project": project,
            "path": "guides",
            "body": make_view_body("Boundary View Probe", probe_prefix),
        }),
    )
    .await
    .unwrap();
    let probe_note_id = probe_created.structured_content["noteId"].as_str().unwrap();
    let probe_concise = call(
        fixture,
        account,
        144,
        "get_note",
        json!({"ref": probe_note_id, "responseFormat": "concise"}),
    )
    .await
    .unwrap();
    let probe_detailed = call(
        fixture,
        account,
        151,
        "get_note",
        json!({"ref": probe_note_id, "responseFormat": "detailed"}),
    )
    .await
    .unwrap();
    // Measure the exact post-overhead `content` cut offset and the serialized
    // `"viewRef":"..."` value position independently for `concise` and
    // `detailed` (`detailed` carries `outline`/`links`/`views` metadata and
    // `"status":"incomplete"` inside the `[nota view]` JSON line).
    let truncated_suffix_len = "…[truncated]".len();
    let view_ref_key = "\"viewRef\":\"";
    let measure_cut =
        |label: &str, probe: &notarium_agents::mcp::McpToolResult| -> (usize, usize) {
            let raw_parsed = check_bounded_json_and_views(label, &probe.content[0].text);
            let raw_content = raw_parsed["content"].as_str().unwrap();
            let raw_view_pos = raw_content
                .find("[nota view] ")
                .unwrap_or_else(|| panic!("{label} raw display must embed [nota view] line"));
            let raw_view_ref_val_pos = raw_view_pos
                + raw_content[raw_view_pos..]
                    .find(view_ref_key)
                    .unwrap_or_else(|| panic!("{label} [nota view] line must include viewRef"))
                + view_ref_key.len();
            let bounded = probe.bounded_display_for_test(32 * 1024, 16_384);
            let bounded_parsed = check_bounded_json_and_views(label, &bounded);
            assert_eq!(bounded_parsed["displayTruncated"], true);
            let bounded_content = bounded_parsed["content"].as_str().unwrap();
            assert!(bounded_content.ends_with("…[truncated]"));
            let cut_pos = bounded_content.len() - truncated_suffix_len;
            (raw_view_ref_val_pos, cut_pos)
        };
    let (concise_raw_ref_pos, concise_cut_pos) = measure_cut("concise", &probe_concise);
    let (detailed_raw_ref_pos, detailed_cut_pos) = measure_cut("detailed", &probe_detailed);
    // Place `[nota view]` so `cut_pos` lands ~18 bytes inside the actual
    // `viewRef` value (accounting for JSON quote escaping inside the line) for
    // BOTH `concise` and `detailed`.
    let straddle_prefix = usize::try_from(
        probe_prefix as isize + (concise_cut_pos as isize - (concise_raw_ref_pos as isize + 18)),
    )
    .expect("concise straddle prefix must stay positive");
    let detailed_straddle_prefix = usize::try_from(
        probe_prefix as isize + (detailed_cut_pos as isize - (detailed_raw_ref_pos as isize + 18)),
    )
    .expect("detailed straddle prefix must stay positive");
    let fit_prefix = detailed_straddle_prefix.saturating_sub(400);

    let assert_cut_inside_view_ref = |label: &str, raw_content: &str, cut_pos: usize| {
        let view_start = raw_content.find("[nota view] ").unwrap();
        let ref_val_start =
            view_start + raw_content[view_start..].find(view_ref_key).unwrap() + view_ref_key.len();
        let ref_val_end = ref_val_start + raw_content[ref_val_start..].find('"').unwrap();
        assert!(
            ref_val_start + 8 < cut_pos && cut_pos + 8 < ref_val_end,
            "{label} fixture must land cut strictly inside viewRef value (ref={ref_val_start}..{ref_val_end}, cut={cut_pos})"
        );
    };

    let straddle_created = call(
        fixture,
        account,
        145,
        "create_note",
        json!({
            "project": project,
            "path": "guides",
            "body": make_view_body("Boundary View Strad", straddle_prefix),
        }),
    )
    .await
    .unwrap();
    let straddle_note_id = straddle_created.structured_content["noteId"]
        .as_str()
        .unwrap();
    let concise_straddle = call(
        fixture,
        account,
        146,
        "get_note",
        json!({"ref": straddle_note_id, "responseFormat": "concise"}),
    )
    .await
    .unwrap();
    let concise_raw_straddle =
        check_bounded_json_and_views("concise raw straddle", &concise_straddle.content[0].text);
    assert_cut_inside_view_ref(
        "concise",
        concise_raw_straddle["content"].as_str().unwrap(),
        concise_cut_pos,
    );
    let bounded_concise = concise_straddle.bounded_display_for_test(32 * 1024, 16_384);
    assert!(bounded_concise.len() <= 32 * 1024);
    let parsed_concise =
        check_bounded_json_and_views("get_note concise straddle", &bounded_concise);
    assert_eq!(parsed_concise["displayTruncated"], true);
    let concise_content = parsed_concise["content"].as_str().unwrap();
    assert!(concise_content.ends_with("…[truncated]"));
    assert!(
        !concise_content.contains("[nota view]"),
        "straddling [nota view] must be dropped atomically rather than severed"
    );

    let detailed_straddle_created = call(
        fixture,
        account,
        152,
        "create_note",
        json!({
            "project": project,
            "path": "guides",
            "body": make_view_body("Boundary View Detal", detailed_straddle_prefix),
        }),
    )
    .await
    .unwrap();
    let detailed_straddle_note_id = detailed_straddle_created.structured_content["noteId"]
        .as_str()
        .unwrap();
    let detailed_straddle = call(
        fixture,
        account,
        150,
        "get_note",
        json!({"ref": detailed_straddle_note_id, "responseFormat": "detailed"}),
    )
    .await
    .unwrap();
    let detailed_raw_straddle =
        check_bounded_json_and_views("detailed raw straddle", &detailed_straddle.content[0].text);
    assert_cut_inside_view_ref(
        "detailed",
        detailed_raw_straddle["content"].as_str().unwrap(),
        detailed_cut_pos,
    );
    let bounded_detailed_straddle = detailed_straddle.bounded_display_for_test(32 * 1024, 16_384);
    assert!(bounded_detailed_straddle.len() <= 32 * 1024);
    let parsed_detailed_straddle =
        check_bounded_json_and_views("get_note detailed straddle", &bounded_detailed_straddle);
    assert_eq!(parsed_detailed_straddle["displayTruncated"], true);
    assert!(
        !parsed_detailed_straddle["content"]
            .as_str()
            .unwrap()
            .contains("[nota view]"),
        "detailed get_note must also drop straddling inline [nota view] atomically"
    );

    let fit_created = call(
        fixture,
        account,
        147,
        "create_note",
        json!({
            "project": project,
            "path": "guides",
            "body": make_view_body("Boundary View Fits!", fit_prefix),
        }),
    )
    .await
    .unwrap();
    let fit_note_id = fit_created.structured_content["noteId"].as_str().unwrap();
    let detailed_fit = call(
        fixture,
        account,
        148,
        "get_note",
        json!({"ref": fit_note_id, "responseFormat": "detailed"}),
    )
    .await
    .unwrap();
    let expected_view_ref = detailed_fit.structured_content["views"][0]["viewRef"]
        .as_str()
        .unwrap();
    let concise_fit = call(
        fixture,
        account,
        149,
        "get_note",
        json!({"ref": fit_note_id, "responseFormat": "concise"}),
    )
    .await
    .unwrap();
    let bounded_concise_fit = concise_fit.bounded_display_for_test(32 * 1024, 16_384);
    assert!(bounded_concise_fit.len() <= 32 * 1024);
    let parsed_concise_fit =
        check_bounded_json_and_views("get_note concise fit", &bounded_concise_fit);
    assert_eq!(parsed_concise_fit["displayTruncated"], true);
    assert!(
        parsed_concise_fit["content"]
            .as_str()
            .unwrap()
            .contains(expected_view_ref),
        "concise get_note with fitting [nota view] must preserve intact viewRef inside content"
    );
    let bounded_detailed = detailed_fit.bounded_display_for_test(32 * 1024, 16_384);
    assert!(bounded_detailed.len() <= 32 * 1024);
    let parsed_detailed = check_bounded_json_and_views("get_note detailed fit", &bounded_detailed);
    assert_eq!(parsed_detailed["displayTruncated"], true);
    assert!(
        parsed_detailed["content"]
            .as_str()
            .unwrap()
            .contains(expected_view_ref),
        "detailed get_note fit must retain intact viewRef directly inside content: {bounded_detailed}"
    );

    let found = call(
        fixture,
        account,
        155,
        "search",
        json!({
            "query":"runtime fixture", "project":project,
        }),
    )
    .await
    .unwrap();
    let results = found.structured_content["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["noteId"], note);
    let recalled = call(
        fixture,
        account,
        156,
        "recall",
        json!({
            "query":"runtime fixture", "budgetTokens":200, "depth":3, "maxPerSource":16,
        }),
    )
    .await
    .unwrap();
    assert!(
        !recalled.structured_content["sources"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(recalled.structured_content["tokens"].as_u64().unwrap() <= 200);
    assert_eq!(recalled.structured_content["truncated"], true);

    // The string fits the tool's character limit but cannot fit a YAML
    // block even on its own. Reject it before resolving the note.
    let missing = NoteId::from_bytes([254; 16]);
    let view_key = notarium_core::ids::ViewKey::from_bytes([254; 16]);
    let oversized = call(
        fixture,
        account,
        170,
        "edit_note",
        json!({
            "ref": missing, "view": {
                "viewRef": format!("{missing}:{view_key}"),
                "common": {"set": {"group_by": "界".repeat(350_000)}}
            }
        }),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(oversized.code(), "validation_failed");

    let rejected = call(fixture, account, 143, "edit_note", json!({
        "ref":note, "operation":"replace", "content":"# Replaced\n", "versionToken":payload["versionToken"],
    })).await.err().unwrap();
    assert_eq!(rejected.code(), "validation_failed");
    let edited = call(
        fixture,
        account,
        144,
        "edit_note",
        json!({
            "ref":note, "view":{"viewRef":view_ref,"options":{"set":{"compact":true}}},
            "versionToken":payload["versionToken"],
        }),
    )
    .await
    .unwrap();
    assert_ne!(
        edited.structured_content["versionToken"],
        payload["versionToken"]
    );

    let renamed = call(
        fixture,
        account,
        145,
        "rename_note",
        json!({"ref":note,"title":"Renamed guide"}),
    )
    .await
    .unwrap();
    assert_eq!(renamed.structured_content["noteId"], note);
    let list = call(
        fixture,
        account,
        146,
        "list_notes",
        json!({"project":project,"path":"guides"}),
    )
    .await
    .unwrap();
    assert_eq!(list.structured_content["folderPage"]["status"], "present");
    assert_eq!(list.structured_content["folderPage"]["noteId"], note);
    let view = call(
        fixture,
        account,
        147,
        "get_note",
        json!({"ref":note,"responseFormat":"concise"}),
    )
    .await
    .unwrap();
    let carrier = view.structured_content["content"].as_str().unwrap();
    assert!(carrier.contains("# Renamed guide"));
    let extracted = extract(
        carrier,
        DocClass::UserDoc,
        &NoteId::parse(note).unwrap(),
        "index",
        None,
    )
    .unwrap();
    let ExtractedDocDelta::Plain(document) = extracted else {
        panic!("expected a plain document")
    };
    let Some(YamlValue::Mapping(config)) = &document.views[0].config else {
        panic!("expected view config")
    };
    let YamlValue::Mapping(options) = &config["options"] else {
        panic!("expected view options")
    };
    assert_eq!(options["compact"], YamlValue::Bool(true));
    assert!(
        view.structured_content["path"]
            .as_str()
            .unwrap()
            .ends_with("/index.md")
    );

    let batch_input = json!({
        "project":project,
        "notes":[
            {"title":"Source","body":"Source body.","links":[
                {"relation":"related","toTitle":"Destination"},
                {"relation":"blocked","toTitle":"Blocked"},
            ]},
            {"title":"Destination","fileName":"batch-target","body":"Destination body.",
                "links":[{"relation":"back","toTitle":"Source"}]},
            {"title":"Blocked","fileName":"batch-target","body":"Conflicting destination."},
            {"title":"Index","body":"Reserved ordinary name."},
            {"title":"Shadowed","body":"[Roadmap]: /docs\n","links":[
                {"relation":"related","toTitle":"Destination"},
                {"relation":"next","toTitle":"Roadmap"}
            ]}
        ],
    });
    let batch = call(fixture, account, 148, "create_notes", batch_input.clone())
        .await
        .unwrap();
    let replay = call(fixture, account, 148, "create_notes", batch_input)
        .await
        .unwrap();
    assert_eq!(batch.structured_content, replay.structured_content);
    let results = batch.structured_content["results"].as_array().unwrap();
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["ok"], true);
    assert_eq!(results[2]["ok"], false);
    assert_eq!(results[2]["error"], "path_conflict");
    assert_eq!(results[3]["ok"], false);
    assert_eq!(results[4]["ok"], false, "shortcut hid a generated link");
    assert_eq!(results[4]["error"], "validation_failed");
    let source = results[0]["noteId"].as_str().unwrap();
    let target = results[1]["noteId"].as_str().unwrap();
    fixture.projections.include_notes([
        NoteId::parse(source).unwrap(),
        NoteId::parse(target).unwrap(),
    ]);
    let first = call(
        fixture,
        account,
        157,
        "list_notes",
        json!({"project":project,"limit":1}),
    )
    .await
    .unwrap()
    .structured_content;
    let cursor = first["nextCursor"].as_str().unwrap();
    let second = call(
        fixture,
        account,
        158,
        "list_notes",
        json!({"project":project,"limit":1,"cursor":cursor}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_ne!(first["items"][0]["noteId"], second["items"][0]["noteId"]);
    let minted = call(fixture, account, 149, "get_note", json!({"ref":source}))
        .await
        .unwrap();
    let carrier = minted.structured_content["content"].as_str().unwrap();
    assert!(carrier.contains(&format!("- related: [[{target}|Destination]]")));
    assert!(carrier.contains("- blocked: [[Blocked]]"));
    assert_eq!(
        minted.structured_content["versionToken"],
        results[0]["versionToken"]
    );
    let destination = call(fixture, account, 166, "get_note", json!({"ref":target}))
        .await
        .unwrap();
    assert!(
        destination.structured_content["content"]
            .as_str()
            .unwrap()
            .contains(&format!("- back: [[{source}|Source]]"))
    );
    let link_input = json!({"from":source,"to":target,"relation":"depends_on"});
    for _ in 0..2 {
        call(fixture, account, 150, "link", link_input.clone())
            .await
            .unwrap();
    }
    let after_link = call(fixture, account, 151, "get_note", json!({"ref":source}))
        .await
        .unwrap();
    assert_eq!(
        after_link.structured_content["content"]
            .as_str()
            .unwrap()
            .matches("depends_on")
            .count(),
        1
    );
    replay_keeps_forward_link_receipt(fixture, space, &project_folder, account, &project).await;
    let unclosed = call(
        fixture,
        account,
        159,
        "create_note",
        json!({
            "project":project,"title":"Unclosed","body":"```text\nstill inside a code fence\n",
        }),
    )
    .await
    .unwrap();
    let unclosed = unclosed.structured_content["noteId"].as_str().unwrap();
    assert_eq!(
        call(
            fixture,
            account,
            160,
            "link",
            json!({
                "from":unclosed,"to":target,"relation":"related",
            })
        )
        .await
        .err()
        .unwrap()
        .code(),
        "validation_failed"
    );

    let created = call(
        fixture,
        account,
        161,
        "create_note",
        json!({
            "project":project,"path":"archive","title":"Archived note","body":"Existing destination"
        }),
    )
    .await
    .unwrap();
    let archived = &created.structured_content["noteId"];
    let conflict = call(
        fixture,
        account,
        167,
        "create_note",
        json!({
            "project":project,"path":"archive","title":"Archived note","body":"Would overwrite",
        }),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(conflict.code(), "path_conflict");
    let original = call(fixture, account, 168, "get_note", json!({"ref":archived}))
        .await
        .unwrap();
    assert_eq!(
        original.structured_content["versionToken"],
        created.structured_content["versionToken"]
    );
    assert!(
        original.structured_content["content"]
            .as_str()
            .unwrap()
            .contains("Existing destination")
    );
    let moved_folder = call(
        fixture,
        account,
        162,
        "move_folder",
        json!({
            "project":project,"folder":"guides","toFolder":"archive",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let renamed_folder = call(
        fixture,
        account,
        163,
        "rename_folder",
        json!({
            "project":project,"folder":"archive/guides","name":"handbook",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_ne!(moved_folder["versionToken"], renamed_folder["versionToken"]);
    // Replaying move_folder after a later rename_folder must preserve the exact
    // original committed versionToken and omit the later tip's mutated path.
    let replayed_move = call(
        fixture,
        account,
        162,
        "move_folder",
        json!({
            "project":project,"folder":"guides","toFolder":"archive",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(replayed_move["outcome"], "applied");
    assert_eq!(replayed_move["folderId"], moved_folder["folderId"]);
    assert_eq!(replayed_move["versionToken"], moved_folder["versionToken"]);
    assert_ne!(
        replayed_move["versionToken"],
        renamed_folder["versionToken"]
    );
    assert!(
        replayed_move.get("path").is_none(),
        "replaying move_folder after a later rename must not leak the later tip path: {replayed_move}"
    );
    let renamed_proj = call(
        fixture,
        account,
        164,
        "rename_project",
        json!({
            "project":project,"slug":"runtime-corpus-renamed",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        renamed_proj["handle"],
        json!(format!("{slug}/runtime-corpus-renamed"))
    );
    let replayed_proj = call(
        fixture,
        account,
        164,
        "rename_project",
        json!({
            "project":project,"slug":"runtime-corpus-renamed",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(replayed_proj, renamed_proj);
    // Replaying rename_folder after renaming its containing ancestor project
    // must preserve the exact original versionToken and omit the mutated live path.
    let replayed_rename_after_proj = call(
        fixture,
        account,
        163,
        "rename_folder",
        json!({
            "project":project,"folder":"archive/guides","name":"handbook",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(replayed_rename_after_proj["outcome"], "applied");
    assert_eq!(
        replayed_rename_after_proj["folderId"],
        renamed_folder["folderId"]
    );
    assert_eq!(
        replayed_rename_after_proj["versionToken"],
        renamed_folder["versionToken"]
    );
    assert!(
        replayed_rename_after_proj.get("path").is_none(),
        "replaying rename_folder after an ancestor project rename must not leak the mutated ancestor path: {replayed_rename_after_proj}"
    );
    let adjusted = call(
        fixture,
        account,
        165,
        "list_notes",
        json!({
            "project":project,"path":"archive/handbook",
        }),
    )
    .await
    .unwrap();
    assert_eq!(adjusted.structured_content["folderPage"]["noteId"], note);

    for _ in 0..2 {
        call(fixture, account, 152, "delete_note", json!({"ref":note}))
            .await
            .unwrap();
    }
    let replayed = call(
        fixture,
        account,
        145,
        "rename_note",
        json!({"ref":note,"title":"Renamed guide"}),
    )
    .await
    .unwrap();
    assert_eq!(
        replayed.structured_content["versionToken"],
        renamed.structured_content["versionToken"]
    );
    assert_eq!(replayed.structured_content["noteId"], note);
    assert!(matches!(
        call(fixture, account, 153, "get_note", json!({"ref":note})).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let list = call(
        fixture,
        account,
        154,
        "list_notes",
        json!({"project":project,"path":"archive/handbook"}),
    )
    .await
    .unwrap();
    assert_eq!(list.structured_content["folderPage"]["status"], "missing");
    assert_eq!(
        list.structured_content["folderPage"]["createWith"]["folderPage"],
        true
    );
}

async fn replay_keeps_forward_link_receipt(
    fixture: &RuntimeFixture,
    space: &SpaceContext,
    project_folder: &FolderId,
    account: &AccountContext,
    project: &str,
) {
    let blocker = call(
        fixture,
        account,
        169,
        "create_note",
        json!({"project":project, "title":"Blocker", "fileName":"retry-target-b", "body":"Occupies B."}),
    )
    .await
    .unwrap();
    let args = json!({
        "project":project,
        "notes":[
            {"title":"Retry source", "path":"loose", "body":"Links to the target.",
                "links":[{"relation":"related", "toTitle":"Retry target"}]},
            {"title":"Retry target", "fileName":"retry-target-a", "body":"First target."},
            {"title":"Retry target", "fileName":"retry-target-b", "body":"Second target."},
        ],
    });
    fixture.projections.lose_next_note_edit_ack();
    let first_err = call(fixture, account, 171, "create_notes", args.clone())
        .await
        .err()
        .expect("lost link-upgrade ack must propagate CommitEffect::Unknown");
    assert!(
        matches!(
            &first_err,
            PortError::Unavailable(failure)
                if failure.effect() == CommitEffect::Unknown
                    && failure.retry() == RetryAdvice::RetrySameCommand
        ),
        "create_notes must surface Unknown/RetrySameCommand instead of swallowing lost link ack into linkError: {first_err:?}"
    );
    let store = &fixture.canonical;
    let loose = store
        .resolve_folder_path(space.clone(), Some(project_folder.clone()), "loose".into())
        .await
        .unwrap()
        .unwrap()
        .reference;
    let source = fixture
        .canonical
        .resolve_note_alias(space.clone(), Some(loose.folder_id.clone()), "Retry source")
        .await
        .unwrap()
        .expect("committed source note must resolve canonically")
        .note_id
        .to_string();
    let target_a = fixture
        .canonical
        .resolve_note_alias(
            space.clone(),
            Some(project_folder.clone()),
            "retry-target-a",
        )
        .await
        .unwrap()
        .expect("committed target note must resolve canonically")
        .note_id
        .to_string();
    let link = format!("- related: [[{target_a}|Retry target]]");
    let observed = call(
        fixture,
        account,
        176,
        "get_note",
        json!({"ref": source, "responseFormat": "concise"}),
    )
    .await
    .unwrap()
    .structured_content;
    let revision = &observed["versionToken"];
    assert!(observed["content"].as_str().unwrap().contains(&link));

    call(
        fixture,
        account,
        173,
        "delete_note",
        json!({"ref":blocker.structured_content["noteId"]}),
    )
    .await
    .unwrap();
    let mark = MarkProject {
        folder: loose.folder_id.clone(),
        project_slug: "retry-links".into(),
        display_name: None,
    };
    store
        .mark_project(
            space.clone(),
            super::project_tree::change(store, space, &loose, mark).await,
        )
        .await
        .unwrap();
    let replay = call(fixture, account, 171, "create_notes", args.clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(replay["results"][2]["ok"], true);
    assert_ne!(
        replay["results"][1]["noteId"],
        replay["results"][2]["noteId"]
    );
    assert_eq!(replay["results"][0]["versionToken"], *revision);
    assert!(replay["results"][0].get("linkError").is_none());

    let manual = call(
        fixture,
        account,
        174,
        "edit_note",
        json!({"ref":source, "operation":"append", "content":"Manual edit.", "versionToken":revision}),
    )
    .await
    .unwrap()
    .structured_content;
    let again = call(fixture, account, 171, "create_notes", args)
        .await
        .unwrap()
        .structured_content;
    assert_eq!(again, replay);
    let live = call(
        fixture,
        account,
        175,
        "get_note",
        json!({"ref":source, "responseFormat":"concise"}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(live["versionToken"], manual["versionToken"]);
    let carrier = live["content"].as_str().unwrap();
    assert!(carrier.contains(&link));
    assert!(carrier.contains("Manual edit."));
}

#[tokio::test]
async fn sqlite_session_profile_budget() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_session_profile_budget(false).await;
}

#[tokio::test]
async fn postgres_session_profile_budget() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_session_profile_budget(true).await;
}

async fn exercise_session_profile_budget(pg: bool) {
    use super::runtime_ability_cases::identity;

    let fixture = RuntimeFixture::open_named(pg, "session_profile_budget").await;
    let human = &fixture.human;
    let personal = fixture.personal_scope().await;
    let note = NoteRef {
        space_id: personal.scope().space_id.clone(),
        note_id: append_note(&fixture, &personal, 1).await,
    };
    // Control bounds the expanded set before deduplicating references. All
    // 41 bundles are valid, but together they exceed the 8192-item limit.
    let mut last = None;
    for tag in 1..=41_u8 {
        let set = fixture
            .control
            .put_context_set(
                human.clone(),
                AccountMutation {
                    identity: identity(&fixture, human, tag).await,
                    input: PutContextSet {
                        id: ContextSetId::from_bytes([tag; 16]),
                        home: note.space_id.clone(),
                        name: format!("Bundle {tag}"),
                        notes: vec![note.clone(); 200],
                        expected: None,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        let scope = fixture
            .control
            .context_scope(human.clone(), ContextScope::Personal)
            .await
            .unwrap();
        let attachment = SetContextAttachment {
            scope: scope.scope,
            expected: scope.revision,
            set: set.id,
            set_revision: set.revision,
            attached: true,
        };
        fixture
            .control
            .set_context_attachment(
                human.clone(),
                AccountMutation {
                    identity: identity(&fixture, human, tag + 50).await,
                    input: attachment.clone(),
                },
            )
            .await
            .unwrap();
        last = Some(attachment);
    }

    let writer = fixture.pat(BearerScope::Write, false).await;
    let args = json!({"role": "system:research"});
    let first = call(&fixture, &writer, 101, "start_session", args.clone())
        .await
        .unwrap()
        .structured_content;
    let id = EpisodeId::parse(first["session"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        first["profile"],
        json!({"alwaysLoad": [], "favorites": [], "truncated": true})
    );
    assert_eq!(first["activeRole"]["name"], "research");
    let resume = json!({"session": {"id": id}});
    for (key, request) in [(101, args), (102, resume.clone())] {
        let reply = call(&fixture, &writer, key, "start_session", request)
            .await
            .unwrap()
            .structured_content;
        assert_eq!(reply["session"]["id"], first["session"]["id"]);
        assert_eq!(reply["activeRole"], first["activeRole"]);
        assert_eq!(reply["profile"], first["profile"]);
    }

    let scope = fixture
        .control
        .context_scope(human.clone(), ContextScope::Personal)
        .await
        .unwrap();
    fixture
        .control
        .set_context_attachment(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, human, 103).await,
                input: SetContextAttachment {
                    expected: scope.revision,
                    attached: false,
                    ..last.unwrap()
                },
            },
        )
        .await
        .unwrap();
    let recovered = call(&fixture, &writer, 104, "start_session", resume)
        .await
        .unwrap()
        .structured_content;
    assert_eq!(recovered["session"]["id"], first["session"]["id"]);
    assert_eq!(recovered["profile"]["truncated"], false);
    assert_eq!(
        recovered["profile"]["alwaysLoad"][0]["noteId"],
        json!(note.note_id)
    );
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_get_note_outline_limit() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_get_note_outline_limit(false).await;
}

#[tokio::test]
async fn postgres_get_note_outline_limit() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_get_note_outline_limit(true).await;
}

async fn exercise_get_note_outline_limit(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "get_note_outline").await;
    let space = fixture.personal_scope().await;
    let note = append_note(&fixture, &space, 1).await;
    let account = &fixture.human;
    let prefix = format!("{}## Last included\n", "#\n".repeat(1023));
    for (key, suffix) in [(2, ""), (4, "# Beyond the outline\nTrailing prose.\n")] {
        let body = format!("{prefix}{suffix}");
        call(
            &fixture,
            account,
            key,
            "edit_note",
            json!({"ref": note, "operation": "replace", "content": body}),
        )
        .await
        .unwrap();
        let result = call(&fixture, account, key + 1, "get_note", json!({"ref": note}))
            .await
            .unwrap();
        let payload = result.structured_content;
        assert_eq!(payload["content"], body);
        let outline = payload["outline"].as_array().unwrap();
        assert_eq!(outline.len(), 1024);
        assert_eq!(outline[0], json!({"level": 1, "title": ""}));
        assert_eq!(outline[1023], json!({"level": 2, "title": "Last included"}));
        if suffix.is_empty() {
            assert!(payload.get("outlineTruncated").is_none());
        } else {
            assert_eq!(payload["outlineTruncated"], true);
            assert!(result.content[0].text.contains("Trailing prose."));
        }
    }
    let concise = call(
        &fixture,
        account,
        6,
        "get_note",
        json!({"ref": note, "responseFormat": "concise"}),
    )
    .await
    .unwrap()
    .structured_content;
    assert!(concise.get("outline").is_none());
    assert!(concise.get("outlineTruncated").is_none());
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_session_relative_folder_mutations_target_the_listed_folder() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_session_relative_folder_mutations_target_the_listed_folder(false).await;
}

#[tokio::test]
async fn postgres_session_relative_folder_mutations_target_the_listed_folder() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_session_relative_folder_mutations_target_the_listed_folder(true).await;
}

async fn exercise_session_relative_folder_mutations_target_the_listed_folder(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "session_folder_scope").await;
    let human = &fixture.human;
    let space = fixture.personal_scope().await;
    let store = fixture
        .canonical
        .read_space(&space.scope().space_id)
        .await
        .unwrap();
    let project = FolderId::from_bytes([101; 16]);
    let in_project = FolderId::from_bytes([102; 16]);
    let in_root = FolderId::from_bytes([103; 16]);
    let self_named = FolderId::from_bytes([109; 16]);
    let self_named_sub = FolderId::from_bytes([110; 16]);
    for (id, parent, name, is_project) in [
        (project.clone(), None, "plans", true),
        (in_project.clone(), Some(project.clone()), "drafts", false),
        (in_root.clone(), None, "drafts", false),
        (
            FolderId::from_bytes([108; 16]),
            Some(project.clone()),
            "archive",
            false,
        ),
        (self_named.clone(), Some(project.clone()), "plans", false),
        (
            self_named_sub.clone(),
            Some(self_named.clone()),
            "sub",
            false,
        ),
    ] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: space.scope().clone(),
                active_epoch: store.active_epoch,
                folder_id: id,
                parent,
                slug: name.into(),
                display_name: name.into(),
                is_project,
                project_slug: is_project.then(|| name.to_owned()),
                actor: human.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    fixture.projections.install(engine::ProjectionFixture {
        view_owner: NoteRef {
            space_id: space.scope().space_id.clone(),
            note_id: NoteId::from_bytes([104; 16]),
        },
        notes: Vec::new(),
    });
    let episode = EpisodeId::from_bytes([105; 16]);
    fixture
        .control
        .start_or_resume_episode(
            human.clone(),
            AccountMutation {
                identity: runtime_ability_cases::identity(&fixture, human, 105).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: episode.clone(),
                        name: None,
                    },
                    project_hint: Some(notarium_core::model::FolderRef {
                        space_id: space.scope().space_id.clone(),
                        folder_id: project.clone(),
                    }),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let list = call(
        &fixture,
        human,
        106,
        "list_notes",
        json!({
            "path":"drafts", "session":episode,
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let listed = &list["folderPage"];
    assert_eq!(listed["folderId"], in_project.as_str(), "{list}");
    let rename = call(
        &fixture,
        human,
        107,
        "rename_folder",
        json!({
            "folder":"drafts", "name":"published", "session":episode,
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(rename["folderId"], listed["folderId"]);
    let moved = call(
        &fixture,
        human,
        108,
        "move_folder",
        json!({
            "folder":"published", "toFolder":"archive", "session":episode,
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(moved["folderId"], listed["folderId"]);
    let snapshot = fixture
        .canonical
        .resolve_folder_path(space.clone(), Some(in_project), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.path, "plans/archive/published");
    let other = fixture
        .canonical
        .resolve_folder_path(space.clone(), Some(in_root), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.path, "drafts");

    // Live-first project-relative resolution: `plans/plans` (`self_named`) and
    // `plans/plans/sub` (`self_named_sub`) win over stripping the project prefix
    // across `list_notes` and `rename_folder`; after renaming `plans/plans` away
    // (leaving a stale alias `plans/plans -> plans/self-moved`), live `plans`
    // (project root) wins over the stale alias.
    let list_self = call(
        &fixture,
        human,
        109,
        "list_notes",
        json!({ "path": "plans", "session": episode }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        list_self["folderPage"]["folderId"],
        self_named.as_str(),
        "live subfolder plans/plans must win over project root: {list_self}"
    );
    let list_self_sub = call(
        &fixture,
        human,
        110,
        "list_notes",
        json!({ "path": "plans/plans/sub", "session": episode }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        list_self_sub["folderPage"]["folderId"],
        self_named_sub.as_str(),
        "live Space-relative plans/plans/sub must resolve cleanly: {list_self_sub}"
    );
    // `create_note` / `create_notes` must likewise prefer live `plans/plans` and
    // `plans/plans/sub` subfolders over stripping the project prefix.
    let project_handle = format!("{}/plans", store.slug);
    let created_in_self = call(
        &fixture,
        human,
        114,
        "create_note",
        json!({
            "project": project_handle,
            "path": "plans",
            "title": "Inside Self Named",
            "body": "Nested under plans/plans",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let created_in_self_id = NoteId::parse(created_in_self["noteId"].as_str().unwrap()).unwrap();
    let created_in_self_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: created_in_self_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        created_in_self_meta.parent,
        Some(self_named.clone()),
        "create_note path=\"plans\" must target live plans/plans subfolder: {created_in_self}"
    );
    let created_in_self_sub = call(
        &fixture,
        human,
        115,
        "create_note",
        json!({
            "project": project_handle,
            "path": "plans/sub",
            "title": "Inside Self Sub",
            "body": "Nested under plans/plans/sub",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let created_in_self_sub_id =
        NoteId::parse(created_in_self_sub["noteId"].as_str().unwrap()).unwrap();
    let created_in_self_sub_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: created_in_self_sub_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        created_in_self_sub_meta.parent,
        Some(self_named_sub.clone()),
        "create_note path=\"plans/sub\" must target live plans/plans/sub subfolder: {created_in_self_sub}"
    );
    let batch_in_self = call(
        &fixture,
        human,
        116,
        "create_notes",
        json!({
            "project": project_handle,
            "notes": [{
                "path": "plans",
                "title": "Batch Inside Self Named",
                "body": "Batch nested under plans/plans",
            }],
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let batch_note_id =
        NoteId::parse(batch_in_self["results"][0]["noteId"].as_str().unwrap()).unwrap();
    let batch_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: batch_note_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        batch_meta.parent,
        Some(self_named.clone()),
        "create_notes path=\"plans\" must target live plans/plans subfolder: {batch_in_self}"
    );
    // `list_notes` folderPage.createWith.path must be project-relative even when a
    // self-named `plans/plans` subfolder exists ("" for project root, "plans" for plans/plans).
    let list_root_with_self = call(
        &fixture,
        human,
        120,
        "list_notes",
        json!({ "project": project_handle }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        list_root_with_self["folderPage"]["folderPath"], "plans",
        "project root folderPath must remain Space-relative: {list_root_with_self}"
    );
    assert_eq!(
        list_root_with_self["folderPage"]["createWith"]["path"], "",
        "project root createWith.path must be empty project-relative path: {list_root_with_self}"
    );
    let list_self_sub = call(
        &fixture,
        human,
        121,
        "list_notes",
        json!({ "project": project_handle, "path": "plans" }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        list_self_sub["folderPage"]["folderPath"], "plans/plans",
        "self-named subfolder folderPath must be Space-relative: {list_self_sub}"
    );
    assert_eq!(
        list_self_sub["folderPage"]["createWith"]["path"], "plans",
        "self-named subfolder createWith.path must be project-relative: {list_self_sub}"
    );
    // When both `plans/plans/sub` and `plans/sub` exist live, creating
    // `path = "plans/sub/new-child"` must prefer live nested `plans/plans/sub/new-child`.
    let _sibling_sub_note = call(
        &fixture,
        human,
        122,
        "create_note",
        json!({
            "project": project_handle,
            "path": "sub",
            "title": "Sibling Sub Note",
            "body": "Creates plans/sub alongside live plans/plans/sub",
        }),
    )
    .await
    .unwrap();
    let nested_new_child = call(
        &fixture,
        human,
        123,
        "create_note",
        json!({
            "project": project_handle,
            "path": "plans/sub/new-child",
            "title": "Nested New Child",
            "body": "Must prefer live plans/plans/sub over plans/sub",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let nested_new_child_id = NoteId::parse(nested_new_child["noteId"].as_str().unwrap()).unwrap();
    let nested_new_child_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: nested_new_child_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let nested_new_child_folder = fixture
        .canonical
        .resolve_folder_path(space.clone(), nested_new_child_meta.parent, String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        nested_new_child_folder.path, "plans/plans/sub/new-child",
        "plans/sub/new-child must nest under live plans/plans/sub: {nested_new_child}"
    );
    // Same-key replay (direction 1): fail commit with NotCommitted while `plans/plans`
    // exists live so `create_path_suffix` journals `stripped_segments = 0`.
    fixture.projections.fail_next_create_note_not_committed();
    let replay_live_args = json!({
        "project": project_handle,
        "path": "plans",
        "title": "Replay Live Self",
        "body": "Journaled stripped_segments=0 must survive plans/plans rename",
    });
    let live_attempt1 = call(
        &fixture,
        human,
        118,
        "create_note",
        replay_live_args.clone(),
    )
    .await;
    assert!(
        live_attempt1.is_err(),
        "first attempt must fail NotCommitted after journaling create_path_suffix"
    );
    let rename_self = call(
        &fixture,
        human,
        111,
        "rename_folder",
        json!({ "folder": "plans", "name": "self-moved", "session": episode }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(rename_self["folderId"], self_named.as_str());
    let created_after_rename = call(
        &fixture,
        human,
        117,
        "create_note",
        json!({
            "project": project_handle,
            "path": "plans",
            "title": "At Root After Rename",
            "body": "Stale alias plans/plans must not hijack project root",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let created_after_rename_id =
        NoteId::parse(created_after_rename["noteId"].as_str().unwrap()).unwrap();
    let created_after_rename_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: created_after_rename_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        created_after_rename_meta.parent,
        Some(project.clone()),
        "after renaming plans/plans away, create_note path=\"plans\" must strip prefix to project root: {created_after_rename}"
    );
    let list_root_after_alias = call(
        &fixture,
        human,
        112,
        "list_notes",
        json!({ "path": "plans", "session": episode }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        list_root_after_alias["folderPage"]["folderId"],
        project.as_str(),
        "live project root must win over stale plans/plans alias: {list_root_after_alias}"
    );
    // Same-key replay (direction 2): while `plans/plans` is absent, fail commit with
    // NotCommitted so `create_path_suffix` journals `stripped_segments = 1` (project root).
    fixture.projections.fail_next_create_note_not_committed();
    let replay_root_args = json!({
        "project": project_handle,
        "path": "plans",
        "title": "Replay Root After Rename",
        "body": "Journaled stripped_segments=1 must survive re-creation of plans/plans",
    });
    let root_attempt1 = call(
        &fixture,
        human,
        119,
        "create_note",
        replay_root_args.clone(),
    )
    .await;
    assert!(
        root_attempt1.is_err(),
        "first attempt while plans/plans is absent must fail NotCommitted after journaling"
    );
    // Now replay key 118: even though `plans/plans` was renamed away, its journaled
    // `stripped_segments = 0` must recreate/land in `plans/plans` (no IdempotencyKeyReused).
    let live_attempt2 = call(&fixture, human, 118, "create_note", replay_live_args)
        .await
        .expect("same-key replay after rename must preserve live-first plans/plans decision")
        .structured_content;
    let live_attempt2_id = NoteId::parse(live_attempt2["noteId"].as_str().unwrap()).unwrap();
    let live_attempt2_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: live_attempt2_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let live_attempt2_folder = fixture
        .canonical
        .resolve_folder_path(space.clone(), live_attempt2_meta.parent, String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        live_attempt2_folder.path, "plans/plans",
        "replayed key 118 must land in plans/plans, got {}",
        live_attempt2_folder.path
    );
    // Now that `plans/plans` exists live again, replay key 119: its journaled
    // `stripped_segments = 1` must STILL land at project root `plans`.
    let root_attempt2 = call(&fixture, human, 119, "create_note", replay_root_args)
        .await
        .expect("same-key replay after plans/plans re-creation must preserve project-root decision")
        .structured_content;
    let root_attempt2_id = NoteId::parse(root_attempt2["noteId"].as_str().unwrap()).unwrap();
    let root_attempt2_meta = fixture
        .canonical
        .get_note_metadata(
            space.clone(),
            notarium_core::ports::GetNote {
                note: root_attempt2_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        root_attempt2_meta.parent,
        Some(project.clone()),
        "replayed key 119 must stay at project root even after plans/plans was recreated: {root_attempt2}"
    );
    let move_self = call(
        &fixture,
        human,
        113,
        "move_folder",
        json!({ "folder": "plans/self-moved", "toFolder": "archive", "session": episode }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(move_self["folderId"], self_named.as_str());
    let moved_snap = fixture
        .canonical
        .resolve_folder_path(space, Some(self_named), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved_snap.path, "plans/archive/self-moved");
    fixture.close().await;
}
