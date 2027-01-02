//! REINDEX (src/backend/commands/indexcmds.c, PostgreSQL 19.0).
//!
//! An index is written again from the rows of its table. The rows
//! themselves are kept in the order of the primary key: that one is part of
//! the table and has no entries of its own. The system catalogs are computed
//! and have none either. What PostgreSQL does in several transactions is one
//! here, so nothing is left behind when it fails.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, Kind, CLASS_DATABASE, CLASS_REL, CLASS_SCHEMA, MAINTAIN};
use crate::analyze::SessionInfo;
use crate::ast::{ReindexKind, ReindexStmt};
use crate::catalog::{Catalog, Index, Table};
use crate::engine::{fill_index, ExecResult};
use crate::error::{code, PgError, PgResult};
use crate::{names, pg_err};
use crate::storage::{Storage, Txn, WriteMode};

/// DECLARE_INDEX() of the catalog headers: index, table
const CATALOG_INDEXES: &[(&str, &str)] = &[
    ("pg_aggregate_fnoid_index", "pg_aggregate"),
    ("pg_am_name_index", "pg_am"),
    ("pg_am_oid_index", "pg_am"),
    ("pg_amop_fam_strat_index", "pg_amop"),
    ("pg_amop_opr_fam_index", "pg_amop"),
    ("pg_amop_oid_index", "pg_amop"),
    ("pg_amproc_fam_proc_index", "pg_amproc"),
    ("pg_amproc_oid_index", "pg_amproc"),
    ("pg_attrdef_adrelid_adnum_index", "pg_attrdef"),
    ("pg_attrdef_oid_index", "pg_attrdef"),
    ("pg_attribute_relid_attnam_index", "pg_attribute"),
    ("pg_attribute_relid_attnum_index", "pg_attribute"),
    ("pg_auth_members_oid_index", "pg_auth_members"),
    ("pg_auth_members_role_member_index", "pg_auth_members"),
    ("pg_auth_members_member_role_index", "pg_auth_members"),
    ("pg_auth_members_grantor_index", "pg_auth_members"),
    ("pg_authid_rolname_index", "pg_authid"),
    ("pg_authid_oid_index", "pg_authid"),
    ("pg_cast_oid_index", "pg_cast"),
    ("pg_cast_source_target_index", "pg_cast"),
    ("pg_class_oid_index", "pg_class"),
    ("pg_class_relname_nsp_index", "pg_class"),
    ("pg_class_tblspc_relfilenode_index", "pg_class"),
    ("pg_collation_name_enc_nsp_index", "pg_collation"),
    ("pg_collation_oid_index", "pg_collation"),
    ("pg_constraint_conname_nsp_index", "pg_constraint"),
    ("pg_constraint_conrelid_contypid_conname_index", "pg_constraint"),
    ("pg_constraint_contypid_index", "pg_constraint"),
    ("pg_constraint_oid_index", "pg_constraint"),
    ("pg_constraint_conparentid_index", "pg_constraint"),
    ("pg_conversion_default_index", "pg_conversion"),
    ("pg_conversion_name_nsp_index", "pg_conversion"),
    ("pg_conversion_oid_index", "pg_conversion"),
    ("pg_database_datname_index", "pg_database"),
    ("pg_database_oid_index", "pg_database"),
    ("pg_db_role_setting_databaseid_rol_index", "pg_db_role_setting"),
    ("pg_default_acl_role_nsp_obj_index", "pg_default_acl"),
    ("pg_default_acl_oid_index", "pg_default_acl"),
    ("pg_depend_depender_index", "pg_depend"),
    ("pg_depend_reference_index", "pg_depend"),
    ("pg_description_o_c_o_index", "pg_description"),
    ("pg_enum_oid_index", "pg_enum"),
    ("pg_enum_typid_label_index", "pg_enum"),
    ("pg_enum_typid_sortorder_index", "pg_enum"),
    ("pg_event_trigger_evtname_index", "pg_event_trigger"),
    ("pg_event_trigger_oid_index", "pg_event_trigger"),
    ("pg_extension_oid_index", "pg_extension"),
    ("pg_extension_name_index", "pg_extension"),
    ("pg_foreign_data_wrapper_oid_index", "pg_foreign_data_wrapper"),
    ("pg_foreign_data_wrapper_name_index", "pg_foreign_data_wrapper"),
    ("pg_foreign_server_oid_index", "pg_foreign_server"),
    ("pg_foreign_server_name_index", "pg_foreign_server"),
    ("pg_foreign_table_relid_index", "pg_foreign_table"),
    ("pg_index_indrelid_index", "pg_index"),
    ("pg_index_indexrelid_index", "pg_index"),
    ("pg_inherits_relid_seqno_index", "pg_inherits"),
    ("pg_inherits_parent_index", "pg_inherits"),
    ("pg_init_privs_o_c_o_index", "pg_init_privs"),
    ("pg_language_name_index", "pg_language"),
    ("pg_language_oid_index", "pg_language"),
    ("pg_largeobject_loid_pn_index", "pg_largeobject"),
    ("pg_largeobject_metadata_oid_index", "pg_largeobject_metadata"),
    ("pg_namespace_nspname_index", "pg_namespace"),
    ("pg_namespace_oid_index", "pg_namespace"),
    ("pg_opclass_am_name_nsp_index", "pg_opclass"),
    ("pg_opclass_oid_index", "pg_opclass"),
    ("pg_operator_oid_index", "pg_operator"),
    ("pg_operator_oprname_l_r_n_index", "pg_operator"),
    ("pg_opfamily_am_name_nsp_index", "pg_opfamily"),
    ("pg_opfamily_oid_index", "pg_opfamily"),
    ("pg_parameter_acl_parname_index", "pg_parameter_acl"),
    ("pg_parameter_acl_oid_index", "pg_parameter_acl"),
    ("pg_partitioned_table_partrelid_index", "pg_partitioned_table"),
    ("pg_policy_oid_index", "pg_policy"),
    ("pg_policy_polrelid_polname_index", "pg_policy"),
    ("pg_proc_oid_index", "pg_proc"),
    ("pg_proc_proname_args_nsp_index", "pg_proc"),
    ("pg_publication_oid_index", "pg_publication"),
    ("pg_publication_pubname_index", "pg_publication"),
    ("pg_publication_namespace_oid_index", "pg_publication_namespace"),
    ("pg_publication_namespace_pnnspid_pnpubid_index", "pg_publication_namespace"),
    ("pg_publication_rel_oid_index", "pg_publication_rel"),
    ("pg_publication_rel_prrelid_prpubid_index", "pg_publication_rel"),
    ("pg_publication_rel_prpubid_index", "pg_publication_rel"),
    ("pg_range_rngtypid_index", "pg_range"),
    ("pg_range_rngmultitypid_index", "pg_range"),
    ("pg_replication_origin_roiident_index", "pg_replication_origin"),
    ("pg_replication_origin_roname_index", "pg_replication_origin"),
    ("pg_rewrite_oid_index", "pg_rewrite"),
    ("pg_rewrite_rel_rulename_index", "pg_rewrite"),
    ("pg_seclabel_object_index", "pg_seclabel"),
    ("pg_sequence_seqrelid_index", "pg_sequence"),
    ("pg_shdepend_depender_index", "pg_shdepend"),
    ("pg_shdepend_reference_index", "pg_shdepend"),
    ("pg_shdescription_o_c_index", "pg_shdescription"),
    ("pg_shseclabel_object_index", "pg_shseclabel"),
    ("pg_statistic_relid_att_inh_index", "pg_statistic"),
    ("pg_statistic_ext_oid_index", "pg_statistic_ext"),
    ("pg_statistic_ext_name_index", "pg_statistic_ext"),
    ("pg_statistic_ext_relid_index", "pg_statistic_ext"),
    ("pg_statistic_ext_data_stxoid_inh_index", "pg_statistic_ext_data"),
    ("pg_subscription_oid_index", "pg_subscription"),
    ("pg_subscription_subname_index", "pg_subscription"),
    ("pg_subscription_rel_srrelid_srsubid_index", "pg_subscription_rel"),
    ("pg_tablespace_oid_index", "pg_tablespace"),
    ("pg_tablespace_spcname_index", "pg_tablespace"),
    ("pg_transform_oid_index", "pg_transform"),
    ("pg_transform_type_lang_index", "pg_transform"),
    ("pg_trigger_tgconstraint_index", "pg_trigger"),
    ("pg_trigger_tgrelid_tgname_index", "pg_trigger"),
    ("pg_trigger_oid_index", "pg_trigger"),
    ("pg_ts_config_cfgname_index", "pg_ts_config"),
    ("pg_ts_config_oid_index", "pg_ts_config"),
    ("pg_ts_config_map_index", "pg_ts_config_map"),
    ("pg_ts_dict_dictname_index", "pg_ts_dict"),
    ("pg_ts_dict_oid_index", "pg_ts_dict"),
    ("pg_ts_parser_prsname_index", "pg_ts_parser"),
    ("pg_ts_parser_oid_index", "pg_ts_parser"),
    ("pg_ts_template_tmplname_index", "pg_ts_template"),
    ("pg_ts_template_oid_index", "pg_ts_template"),
    ("pg_type_oid_index", "pg_type"),
    ("pg_type_typname_nsp_index", "pg_type"),
    ("pg_user_mapping_oid_index", "pg_user_mapping"),
    ("pg_user_mapping_user_server_index", "pg_user_mapping"),
];

/// The catalog an index is on
fn catalog_index(key: &str) -> Option<u32> {
    if names::explicit(key).is_some_and(|s| s != "pg_catalog") {
        return None;
    }
    let (_, t) = CATALOG_INDEXES.iter().find(|x| x.0 == names::bare(key))?;
    crate::syscat::lookup(&names::qualified("pg_catalog", t)).map(|d| d.oid)
}

/// An index of a system catalog cannot move
fn system(name: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot move system relation \"{}\"", names::bare(name)))
}

fn qualified(key: &str) -> String {
    format!("{}.{}", names::schema_of(key), names::bare(key))
}

/// PreventInTransactionBlock()
fn alone(in_block: bool, what: &str) -> PgResult<()> {
    if in_block {
        return pg_err!(code::ACTIVE_SQL_TRANSACTION, "{what} cannot run inside a transaction block");
    }
    Ok(())
}

/// reindex_index()
fn rebuild(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, idx: &Index) -> PgResult<()> {
    storage.mark_ddl_index(txn, t.oid)?;
    for (key, _) in storage.scan(txn, idx.oid)? {
        storage.write(txn, idx.oid, key, WriteMode::Delete, None)?;
    }
    fill_index(storage, txn, (cat, info), t, idx, &storage.scan(txn, t.oid)?)
}

fn has_toast(t: &Table) -> bool {
    t.columns.iter().any(|c| crate::syscat::type_storage(&c.ty) != "p")
}

pub fn exec(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &ReindexStmt, in_block: bool) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("REINDEX");
    if s.concurrently {
        alone(in_block, "REINDEX CONCURRENTLY")?;
    }
    let to = s.tablespace.as_ref().map(|n| crate::tablespace::destination(cat, info, n)).transpose()?;
    let moved = to.is_some_and(|t| t != crate::tablespace::DEFAULT);
    let catalogs = || PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot reindex system catalogs concurrently");
    let role = info.me.role;
    let name = s.name.as_deref().unwrap_or("");
    // the indexes to write again; None: the primary key
    let mut todo: Vec<(&Table, Option<&Index>)> = Vec::new();
    fn all(t: &Table) -> impl Iterator<Item = (&Table, Option<&Index>)> {
        t.unique.iter().filter(|u| u.primary).map(move |_| (t, None)).chain(t.indexes.iter().map(move |i| (t, Some(i))))
    }
    match s.kind {
        ReindexKind::Index => {
            // RangeVarCallbackForReindexIndex()
            let Some(t) = cat.index_owner(name) else {
                if cat.relation_exists(name) || crate::syscat::lookup(name).is_some() {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not an index", names::bare(name));
                }
                if let Some(rel) = catalog_index(name) {
                    if !cat.sec.allows(Kind::Table, CLASS_REL, rel, role, MAINTAIN) {
                        return Err(acl::denied(Kind::Index, names::bare(name)));
                    }
                    return if s.concurrently { Err(catalogs()) } else if moved { Err(system(name)) } else { Ok(r) };
                }
                return Err(cat.missing(name));
            };
            if !cat.sec.allows(Kind::Table, CLASS_REL, t.oid, role, MAINTAIN) {
                return Err(acl::denied(Kind::Index, names::bare(name)));
            }
            let own = t.indexes.iter().find(|i| i.name == names::bare(name));
            if t.partitioned() {
                alone(in_block, "REINDEX INDEX").map_err(|e| e.with_context(format!("while reindexing partitioned index \"{}\"", qualified(name))))?;
                // the indexes of the partitions that belong to it
                let mut above = vec![own.map_or(0, |i| i.oid)];
                for c in cat.inheritors(t).into_iter().skip(1) {
                    match own {
                        None => todo.extend(all(c).filter(|(c, i)| i.is_none() && !c.partitioned())),
                        Some(_) => {
                            for i in c.indexes.iter().filter(|i| i.parent != 0 && above.contains(&i.parent)).collect::<Vec<_>>() {
                                above.push(i.oid);
                                if !c.partitioned() {
                                    todo.push((c, Some(i)));
                                }
                            }
                        }
                    }
                }
            } else {
                todo.push((t, own));
            }
        }
        ReindexKind::Table => {
            // RangeVarCallbackMaintainsTable()
            let Some((kind, oid)) = acl::relation(cat, name) else {
                if cat.relation_exists(name) || catalog_index(name).is_some() {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table or materialized view", names::bare(name));
                }
                return Err(cat.missing(name));
            };
            if !matches!(kind, Kind::Table | Kind::MatView) {
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table or materialized view", names::bare(name));
            }
            acl::check_relation(cat, info, name, MAINTAIN)?;
            let Some(t) = cat.tables.values().find(|t| t.oid == oid) else {
                let first = CATALOG_INDEXES.iter().find(|x| x.1 == names::bare(name));
                return match first {
                    _ if s.concurrently => Err(catalogs()),
                    Some((i, _)) if moved => Err(system(i)),
                    _ => Ok(r),
                };
            };
            if t.partitioned() {
                alone(in_block, "REINDEX TABLE").map_err(|e| e.with_context(format!("while reindexing partitioned table \"{}\"", qualified(name))))?;
                todo.extend(cat.inheritors(t).into_iter().filter(|c| !c.partitioned()).flat_map(all));
            } else {
                todo.extend(all(t));
                if todo.is_empty() && !has_toast(t) {
                    let what = if s.concurrently && !names::schema_of(&t.name).starts_with("pg_temp") { "that can be reindexed concurrently" } else { "to reindex" };
                    return Ok(r.with_notice(format!("table \"{}\" has no indexes {what}", names::bare(name))));
                }
            }
        }
        ReindexKind::Schema | ReindexKind::System | ReindexKind::Database => {
            // ReindexMultipleTables()
            alone(in_block, match s.kind {
                ReindexKind::Schema => "REINDEX SCHEMA",
                ReindexKind::System => "REINDEX SYSTEM",
                _ => "REINDEX DATABASE",
            })?;
            if s.kind == ReindexKind::System && s.concurrently {
                return Err(catalogs());
            }
            let maintains = cat.sec.has_privs_of(role, 6337 /* pg_maintain */);
            let mut skipped = s.kind == ReindexKind::Database && s.concurrently;
            if s.kind == ReindexKind::Schema {
                let Some(oid) = crate::syscat::namespaces(cat).into_iter().find(|n| n.1 == name).map(|n| n.0) else { return Err(names::no_schema(name)) };
                if !cat.sec.owns(role, CLASS_SCHEMA, oid) && !maintains {
                    return Err(acl::not_owner(Kind::Schema, name));
                }
                skipped = name == "pg_catalog" && s.concurrently;
                todo.extend(cat.tables.values().filter(|t| names::schema_of(&t.name) == name && !t.partitioned()).flat_map(all));
            } else {
                if s.name.as_ref().is_some_and(|n| *n != info.database) {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "can only reindex the currently open database");
                }
                if !cat.sec.owns(role, CLASS_DATABASE, crate::syscat::DATABASE_OID) && !maintains {
                    return Err(acl::not_owner(Kind::Database, &info.database));
                }
                if s.kind == ReindexKind::Database {
                    todo.extend(cat.tables.values().filter(|t| !t.partitioned() && !names::elsewhere(&t.name)).flat_map(all));
                }
            }
            if skipped {
                r.notices.push(("WARNING", "cannot reindex system catalogs concurrently, skipping all".into()));
            }
        }
    }
    if to == Some(crate::tablespace::GLOBAL) && !todo.is_empty() {
        return match s.concurrently {
            true => pg_err!(code::INVALID_PARAMETER_VALUE, "cannot move non-shared relation to tablespace \"pg_global\""),
            false => pg_err!(code::INVALID_PARAMETER_VALUE, "only shared relations can be placed in pg_global tablespace"),
        };
    }
    let mut moved = Vec::new();
    for (t, idx) in todo {
        if let Some(i) = idx {
            rebuild(storage, txn, cat, info, t, i)?;
        }
        if let Some(to) = to {
            let primary = || t.unique.iter().find(|u| u.primary).map(|u| u.name.clone());
            moved.extend(idx.map(|i| i.name.clone()).or_else(primary).map(|n| (t.oid, n, to)));
        }
        let primary = || t.unique.iter().find(|u| u.primary).and_then(|u| crate::inherit::indexes(t).into_iter().find(|i| i.name == u.name)).map(|i| i.oid);
        if let Some(oid) = idx.map(|i| i.oid).or_else(primary) {
            crate::event_trigger::reindexed(oid);
        }
        if s.verbose {
            let n = match idx {
                Some(i) => i.name.clone(),
                None => t.unique.iter().find(|u| u.primary).map(|u| u.name.clone()).unwrap_or_default(),
            };
            r.notices.push(("INFO", format!("index \"{n}\" was reindexed")));
        }
    }
    let mut tables: std::collections::HashMap<u32, Table> = Default::default();
    for (oid, n, to) in moved {
        // (with what the ones before it have changed)
        let Some(t) = cat.table_by_oid(oid) else { continue };
        let t = tables.entry(oid).or_insert_with(|| t.clone());
        crate::tablespace::set_index(storage, txn, t, &n, to)?;
        let mut new = t.clone();
        crate::tablespace::move_index(storage, txn, &mut new, &n, to)?;
        *t = new;
    }
    Ok(r)
}
