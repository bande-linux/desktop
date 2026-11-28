use std::collections::VecDeque;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bande_protocols::server::bande_approval_question_v1::{self, BandeApprovalQuestionV1};
use bande_protocols::server::bande_approval_v1::{self, BandeApprovalV1};
use smithay::desktop::{LayerMap, layer_map_for_output};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Point};

use crate::session::SessionRole;
use crate::state::{ClientState, State, is_mapped};
use crate::trust::Claimant;

pub(crate) const APPROVAL: &str = "/usr/bin/bande-approval";
const VERSION: u32 = 1;
const MOST_WAITING: usize = 32;
const SETTLED: Duration = Duration::from_secs(2);

pub(crate) struct Asked {
    pub(crate) question: BandeApprovalQuestionV1,
    pub(crate) channel: OwnedFd,
    pub(crate) program: PathBuf,
}

pub(crate) struct Questions {
    pub(crate) waiting: VecDeque<Asked>,
    pub(crate) shown: Option<BandeApprovalQuestionV1>,
    last_asker: Option<PathBuf>,
    manifests: PathBuf,
    owners: Vec<PathBuf>,
    owners_read: Option<SystemTime>,
}

impl Default for Questions {
    fn default() -> Self {
        Self::reading(PathBuf::from(bande_intents::MANIFESTS))
    }
}

impl Questions {
    pub(crate) fn reading(manifests: PathBuf) -> Self {
        Self {
            waiting: VecDeque::new(),
            shown: None,
            last_asker: None,
            manifests,
            owners: Vec::new(),
            owners_read: None,
        }
    }

    fn owners(&mut self) -> &[PathBuf] {
        let changed = match newest_change(&self.manifests) {
            Ok(changed) => Some(changed),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(
                        "cannot tell whether {} changed: {error}",
                        self.manifests.display()
                    );
                }
                None
            }
        };
        if changed.is_none() || changed != self.owners_read {
            self.owners = bande_intents::Manifests::read(&self.manifests)
                .iter()
                .map(|manifest| manifest.program.clone())
                .collect();
            self.owners_read = changed.filter(|at| at.elapsed().is_ok_and(|age| age >= SETTLED));
        }
        &self.owners
    }

    pub(crate) fn next(&mut self) -> Option<Asked> {
        let other = self.waiting.iter().position(|asked| {
            self.last_asker
                .as_ref()
                .is_none_or(|last| *last != asked.program)
        });
        self.waiting.remove(other.unwrap_or(0))
    }

    pub(crate) fn show(&mut self, asked: Asked) {
        self.last_asker = Some(asked.program);
        self.shown = Some(asked.question);
    }
}

fn newest_change(folder: &Path) -> io::Result<SystemTime> {
    let mut newest = fs::metadata(folder)?.modified()?;
    for entry in fs::read_dir(folder)? {
        newest = newest.max(fs::metadata(entry?.path())?.modified()?);
    }
    Ok(newest)
}

pub(crate) fn create_global(display: &DisplayHandle) {
    display.create_global::<State, BandeApprovalV1, ()>(VERSION, ());
}

pub(crate) fn is_approval(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|state| state.role == Some(SessionRole::Approval))
}

fn installed_program(client: &Client) -> Option<&Path> {
    let state = client.get_data::<ClientState>()?;
    match (&state.claimant, state.sandboxed) {
        (Some(Claimant::Program(path)), false) => Some(path),
        _ => None,
    }
}

impl State {
    fn owner_program(&mut self, client: &Client) -> Option<PathBuf> {
        let program = installed_program(client)?;
        self.questions
            .owners()
            .iter()
            .any(|owner| owner == program)
            .then(|| program.to_path_buf())
    }

    pub(crate) fn approval_surface(
        &self,
        screen: usize,
    ) -> Option<(WlSurface, Point<i32, Logical>)> {
        self.approval_in(screen, &layer_map_for_output(&self.screens[screen].output))
    }

    pub(crate) fn approval_in(
        &self,
        screen: usize,
        map: &LayerMap,
    ) -> Option<(WlSurface, Point<i32, Logical>)> {
        map.layers()
            .filter(|layer| {
                let surface = layer.wl_surface();
                surface.client().is_some_and(|client| is_approval(&client)) && is_mapped(surface)
            })
            .find_map(|layer| {
                let location = self.layer_location(screen, map, layer)?;
                Some((
                    layer.wl_surface().clone(),
                    self.screens[screen].settings.position + location,
                ))
            })
    }

    pub(crate) fn is_asking(&self) -> bool {
        !self.is_locked()
            && (0..self.screens.len()).any(|screen| self.approval_surface(screen).is_some())
    }

    pub(crate) fn guards_input(&self) -> bool {
        self.is_locked() || self.is_asking()
    }

    fn forget_question(&mut self, question: &BandeApprovalQuestionV1) {
        self.questions
            .waiting
            .retain(|asked| &asked.question != question);
        if self.questions.shown.as_ref() == Some(question) {
            self.questions.shown = None;
        }
    }
}

impl GlobalDispatch<BandeApprovalV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<BandeApprovalV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        installed_program(&client).is_some()
    }
}

impl Dispatch<BandeApprovalV1, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &BandeApprovalV1,
        request: bande_approval_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let bande_approval_v1::Request::Ask { question, channel } = request else {
            return;
        };
        let question = data_init.init(question, ());
        match state.owner_program(client) {
            Some(program)
                if state
                    .questions
                    .waiting
                    .iter()
                    .filter(|asked| asked.program == program)
                    .count()
                    >= MOST_WAITING =>
            {
                tracing::warn!("{} asks too many questions at once", program.display());
            }
            Some(program) => state.questions.waiting.push_back(Asked {
                question,
                channel,
                program,
            }),
            None => tracing::warn!("a program no intents manifest names asked the person"),
        }
    }
}

impl Dispatch<BandeApprovalQuestionV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &BandeApprovalQuestionV1,
        _request: bande_approval_question_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        question: &BandeApprovalQuestionV1,
        _data: &(),
    ) {
        state.forget_question(question);
    }
}
