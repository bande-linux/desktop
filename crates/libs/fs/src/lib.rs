mod batch;
mod extension;
mod group;
mod listing;
mod naming;
mod operations;
mod ops;
mod partial;
mod permissions;
mod suitable;
mod trash;
mod undo;
mod usage;
mod watch;

use std::sync::LazyLock;

pub use batch::{
    BatchItem, BatchProblem, Numbering, RenameRule, new_name, plan_renames, rename_all,
};
pub use extension::{extension_hidden, hidden_extension, set_extension_hidden};
pub use group::{
    ARCHIVES, AppGroup, DOCUMENTS, DateGroup, Group, GroupBy, KindGroup, SizeGroup, group_of,
    kind_of,
};
pub use listing::{
    Entry, HIDDEN_LIST, Kind, Listing, Recency, Sort, SortBy, compare, format_civil_date,
    format_date, format_list_date, format_size, hidden_names, is_hidden, list, list_date,
    list_trash, merge, natural_order, same_letter, same_volume, sort,
};
pub use naming::{
    ExtensionChange, duplicate_name, keep_both_name, typed_location, untitled_folder,
};
pub use operations::{Finished, Operations, Purpose, Running};
pub use ops::{
    Answer, Change, Conflict, Contents, Failure, Format, Job, Landing, MOST_SCANNED, Outcome,
    Problem, Progress, Refusal, RenameError, Report, Resolution, Shortfall, Task, archive_contents,
    archive_path, can_extract, check_name, list_archive, make_alias, new_document, new_folder,
    rename, rename_new, split_archive,
};
pub use partial::{is_partial, partial_path};
pub use permissions::{
    Access, Class, access, apply_to_enclosed, own_groups, runnable, set_group, set_mode,
    with_access, with_runnable,
};
pub use suitable::{suits_folder, suits_tree};
pub use trash::{Trash, TrashDir, TrashItem, erase, forget, restore_to};
pub use undo::{Action, History, Step};
pub use usage::{Tally, tally, usage};
pub use watch::{FolderChanges, FolderWatch};

static DATES: LazyLock<bande_datetime::DateFormats> =
    LazyLock::new(bande_datetime::DateFormats::from_env);
