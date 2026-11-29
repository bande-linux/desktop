mod app_languages;
mod apps;
mod autostart;
mod dirs;
mod entry;
mod file;
mod file_manager;
mod icon;
mod identity;
mod installed;
mod launch;
mod mime;
mod mimeapps;
mod reopen;
mod saver;
mod units;
mod uri;

pub use app_languages::{app_language, app_languages, set_app_language};
pub use apps::{Apps, FileTypes, OpenWithChoice};
pub use autostart::{autostart_dir, opens_at_login, set_open_at_login};
pub use dirs::{UserDir, read_user_dirs, user_dir, user_folder};
pub use entry::{
    CURRENT_DESKTOP, DesktopAction, DesktopEntry, Locale, applications, current_desktops,
    data_dirs, find_executable, handlers, own_code_replaced, own_executable, runs_replaced_code,
};
pub use file::{change_file, rename_new, replace_file, replace_private_file, sync_folder};
pub use file_manager::{FILE_MANAGER, FILE_MANAGER_PATH, show_items};
pub use icon::{FALLBACK_THEME, ICON_THEMES, find_icon};
pub use identity::{
    app_for_identity, app_name, find_app, find_app_for_process, notifying_app, notifying_app_name,
    running_app, write_launcher,
};
pub use installed::{InstallWatch, is_installed};
pub use launch::{
    ACTIVATION_TOKEN, ExecError, LaunchError, OpenError, TERMINAL, TERMINAL_APP_ID,
    adopt_service_oom_score, follow_oom_kills, launch, launch_action, launch_with,
    launch_with_arguments, open, open_with, place_tab_in_scope, spawn_detached,
    tab_ran_out_of_memory, wait_for_exit,
};
pub use mime::{DIRECTORY, MimeDatabase, OCTET_STREAM, TEXT_PLAIN, escape_xml, unescape_xml};
pub use mimeapps::{
    DESKTOP_SHOWN, LOGIN_WINDOW_FOLDER, LOGIN_WINDOW_SHOWN, MimeApps, cache_home, config_dirs,
    config_home, data_home, mimeapps_paths, runtime_dir, set_default_app, state_home,
};
pub use reopen::{
    crashed_apps_file, forget_saved_windows, global_shortcuts_file, listed_apps,
    remember_running_apps, reopen_file, reopen_listed_apps, reopening_marker,
    running_apps_contents, running_apps_file, saved_windows_file, set_aside_apps_of_unclean_end,
    take_apps_to_reopen,
};
pub use saver::{Saver, finish_writes, finish_writes_on_terminate};
pub use units::{cgroup_unit, is_scope_of, is_tab, unit_app_ids};
pub use uri::{file_uri, path_from_file_uri, percent_decode, percent_encode};
