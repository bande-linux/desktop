use bande_compositor::SessionRole;
use bande_protocols::client::bande_shell_v1::{self, BandeShellV1, SessionEnd};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{
    self, ExtForeignToplevelListV1,
};

use crate::{Compositor, Globals, TestClient};

impl TestClient {
    pub fn connect_as_shell(server: &mut Compositor) -> Self {
        let (client_end, server_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        server
            .insert_session_client(server_end, SessionRole::Shell)
            .expect("insert shell client");
        Self::from_socket(server, client_end)
    }

    pub fn connect_as_screenshot_tool(server: &mut Compositor) -> Self {
        let (client_end, server_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        server
            .insert_session_client(server_end, SessionRole::Screenshot)
            .expect("insert screenshot tool");
        Self::from_socket(server, client_end)
    }

    pub fn connect_as_lock_screen(server: &mut Compositor) -> Self {
        let (client_end, server_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        server
            .insert_session_client(server_end, SessionRole::LockScreen)
            .expect("insert lock screen");
        Self::from_socket(server, client_end)
    }

    pub fn connect_as_approval_prompt(server: &mut Compositor) -> Self {
        let (client_end, server_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        server
            .insert_session_client(server_end, SessionRole::Approval)
            .expect("insert approval prompt");
        Self::from_socket(server, client_end)
    }

    pub fn join_shell(&mut self, server: &mut Compositor) {
        let _: BandeShellV1 = self.bind("bande_shell_v1", 1);
        let _: ExtForeignToplevelListV1 = self.bind("ext_foreign_toplevel_list_v1", 1);
        self.exchange(server);
    }

    pub fn listen_as_shell(&mut self, server: &mut Compositor) {
        let _: BandeShellV1 = self.bind("bande_shell_v1", 5);
        self.exchange(server);
    }

    pub fn show_windows(&mut self, server: &mut Compositor, app_id: &str) {
        let shell: BandeShellV1 = self.bind("bande_shell_v1", 1);
        shell.show_windows(app_id.to_owned());
        self.exchange(server);
    }

    pub fn confirm_session_end(&mut self, server: &mut Compositor, ending: SessionEnd) {
        let shell: BandeShellV1 = self.bind("bande_shell_v1", 1);
        shell.confirm_session_end(ending);
        self.exchange(server);
    }

    pub fn set_app_id(&mut self, server: &mut Compositor, index: usize, app_id: &str) {
        self.windows[index].2.set_app_id(app_id.to_owned());
        self.exchange(server);
    }
}

delegate_noop!(Globals: ignore ExtForeignToplevelHandleV1);

impl Dispatch<BandeShellV1, ()> for Globals {
    fn event(
        _: &mut Self,
        shell: &BandeShellV1,
        event: bande_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let bande_shell_v1::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Globals {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Globals, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}
