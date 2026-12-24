pub mod agent;
pub mod archive_index;
pub mod backup_prune;
pub mod browser_links;
pub mod categories;
#[cfg(windows)]
pub mod cli_reader;
pub mod columns;
pub mod combined_data;
pub mod conflicts;
pub mod controller;
pub mod download_files;
pub mod download_install;
pub mod download_scheduler;
pub mod download_transfer;
pub mod downloads;
pub mod encoding;
pub mod executable_catalog;
pub mod executables;
pub mod extensions;
pub mod f4se_root_setup;
pub mod f4se_setup;
pub mod file_actions;
pub mod fomod;
pub mod folder_actions;
pub mod history_prune;
pub mod installation;
pub mod installer_archives;
pub mod installer_context;
pub mod installer_preview;
pub mod installer_versions;
pub mod instances;
pub mod library_view;
pub mod loot;
pub mod launch_resolution;
pub mod library;
pub mod library_runtime;
pub mod metadata;
pub mod metadata_observer;
pub mod migration;
pub mod mo2_import;
pub mod mo2_inspection;
pub mod mo2_migration;
pub mod native_builder;
pub mod nexus;
pub mod nexus_auth;
pub mod nexus_batch;
pub mod nexus_categories;
pub mod nexus_links;
pub mod nexus_reviews;
pub mod nexus_state;
pub mod nexus_transport;
pub mod nxm_instances;
pub mod organization;
pub mod overwrite;
pub mod data_root;
pub mod package;
pub mod payload;
pub mod pe_metadata;
#[cfg(windows)]
pub mod pipe_peers;
pub mod plugin_files;
pub mod plugin_inventory;
pub mod plugin_priority;
pub mod plugin_state;
pub mod process_identity;
#[cfg(windows)]
pub mod process_supervision;
pub mod profile_backup;
pub mod profile_recipes;
pub mod profile_state;
#[cfg(windows)]
pub mod read_process;
pub mod reference_overlay;
pub mod reference_removal;
pub mod reference_sources;
pub mod runtime;
pub mod runtime_helper;
pub mod runtime_plan;
pub mod runtime_windows;
pub mod save_backups;
pub mod save_inspection;
pub mod save_transfer;
pub mod saves;
pub mod sevenzip;
pub mod source_metadata;
pub mod status;
pub mod target_profiles;
pub mod target_removal;
pub mod target_review;
pub mod target_settings;
pub mod target_sources;
pub mod transactions;
pub mod trees;
pub mod update_schedule;
pub mod db;
pub mod error;
pub mod fs;
pub mod host;
pub mod ini;
pub mod keys;
pub mod lease;
pub mod op;
pub mod sessions;
pub mod text;
#[cfg(test)]
mod tests {
    use super::fs::windows_arguments;

    #[test]
    fn windows_quoting_and_unicode() {
        assert_eq!(
            windows_arguments(r#"-x "a b" "" α"#).unwrap(),
            vec!["-x", "a b", "", "α"]
        );
        assert_eq!(
            windows_arguments(r#""a""b" c\\d"#).unwrap(),
            vec!["a\"b", "c\\\\d"]
        );
    }
}
