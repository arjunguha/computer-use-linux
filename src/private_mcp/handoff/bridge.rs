//! A single-client Wayland display for rootful Xwayland -shm. Its only client
//! gets a socket pair, no public socket and no host input devices. Xwayland
//! submits the root image here before the host draws its controls.
use super::super::SIZE;
use anyhow::Result;
use std::{
    fs::File,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    process::Stdio,
    sync::{Arc, Mutex, Weak},
    time::Instant,
};
use tokio::{io::unix::AsyncFd, process::Command};
use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_server::{
    protocol::*, Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
};
use winit::window::Window;

#[derive(Default)]
pub(super) struct Frame {
    pub pixels: Vec<u32>,
    pub window: Weak<Window>,
}

struct Bridge {
    frame: Arc<Mutex<Frame>>,
    start: Instant,
    pending: Option<wl_buffer::WlBuffer>,
    callbacks: Vec<wl_callback::WlCallback>,
}
struct Buffer {
    file: Arc<File>,
    offset: u64,
    root_layout: bool,
}

pub(super) fn connect(
    host: &mut Command,
    frame: Arc<Mutex<Frame>>,
) -> Result<tokio::task::JoinHandle<Result<()>>> {
    let (socket, child) = UnixStream::pair()?;
    host.env("WAYLAND_SOCKET", "0")
        .stdin(Stdio::from(OwnedFd::from(child)));
    let display = Display::<Bridge>::new()?;
    let mut handle = display.handle();
    handle.create_global::<Bridge, wl_compositor::WlCompositor, _>(4, ());
    handle.create_global::<Bridge, wl_shm::WlShm, _>(1, ());
    handle.create_global::<Bridge, wl_output::WlOutput, _>(2, ());
    handle.create_global::<Bridge, xdg_wm_base::XdgWmBase, _>(1, ());
    handle.insert_client(socket, Arc::new(()))?;
    let mut state = Bridge {
        frame,
        start: Instant::now(),
        pending: None,
        callbacks: Vec::new(),
    };
    // SAFETY: AsyncFd owns a private duplicate for its entire lifetime.
    let mut fd = unsafe { AsyncFd::register(display.as_fd().try_clone_to_owned()?) }?;
    Ok(tokio::spawn(async move {
        let mut display = display;
        loop {
            let mut ready = fd.readable_mut().await?;
            ready.clear_ready();
            display.dispatch_clients(&mut state)?;
            display.flush_clients()?;
        }
    }))
}

macro_rules! global {
    ($ty:ty, $object:ident, $body:block) => {
        impl GlobalDispatch<$ty, ()> for Bridge {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                res: New<$ty>,
                _: &(),
                init: &mut DataInit<'_, Self>,
            ) {
                let $object = init.init(res, ());
                $body
            }
        }
    };
}

global!(wl_compositor::WlCompositor, _object, {});
global!(xdg_wm_base::XdgWmBase, _object, {});
global!(wl_shm::WlShm, shm, {
    shm.format(wl_shm::Format::Argb8888);
    shm.format(wl_shm::Format::Xrgb8888);
});
global!(wl_output::WlOutput, output, {
    output.geometry(
        0,
        0,
        339,
        212,
        wl_output::Subpixel::Unknown,
        "Private".into(),
        "Display".into(),
        wl_output::Transform::Normal,
    );
    output.mode(
        wl_output::Mode::Current | wl_output::Mode::Preferred,
        SIZE.0.into(),
        SIZE.1.into(),
        60000,
    );
    if output.version() >= 2 {
        output.scale(1);
        output.done();
    }
});

macro_rules! requests {
    ($ty:ty, $data:ty, |$state:ident,$resource:ident,$req:ident,$user:ident,$init:ident| $body:block) => {
        impl Dispatch<$ty,$data> for Bridge {
            fn request($state:&mut Self,_:&Client,$resource:&$ty,$req:<$ty as Resource>::Request,$user:&$data,_:&DisplayHandle,$init:&mut DataInit<'_,Self>) $body
        }
    }
}
requests!(wl_output::WlOutput, (), |_s, _r, _q, _d, _i| {});
requests!(wl_region::WlRegion, (), |_s, _r, _q, _d, _i| {});
requests!(wl_buffer::WlBuffer, Buffer, |_s, _r, _q, _d, _i| {});
requests!(wl_callback::WlCallback, (), |_s, _r, _q, _d, _i| {});
requests!(xdg_toplevel::XdgToplevel, (), |_s, _r, _q, _d, _i| {});
requests!(wl_compositor::WlCompositor, (), |_s, _r, q, _d, init| {
    match q {
        wl_compositor::Request::CreateSurface { id } => {
            init.init(id, ());
        }
        wl_compositor::Request::CreateRegion { id } => {
            init.init(id, ());
        }
        _ => {}
    }
});
requests!(xdg_wm_base::XdgWmBase, (), |_s, _r, q, _d, init| {
    if let xdg_wm_base::Request::GetXdgSurface { id, .. } = q {
        init.init(id, ());
    }
});
requests!(xdg_surface::XdgSurface, (), |_s, surface, q, _d, init| {
    if let xdg_surface::Request::GetToplevel { id } = q {
        let top = init.init(id, ());
        top.configure(
            SIZE.0.into(),
            SIZE.1.into(),
            (xdg_toplevel::State::Activated as u32)
                .to_ne_bytes()
                .to_vec(),
        );
        surface.configure(1);
    }
});
requests!(wl_shm::WlShm, (), |_s, _r, q, _d, init| {
    if let wl_shm::Request::CreatePool { id, fd, .. } = q {
        init.init(id, Arc::new(File::from(fd)));
    }
});
requests!(
    wl_shm_pool::WlShmPool,
    Arc<File>,
    |_s, _r, q, file, init| {
        if let wl_shm_pool::Request::CreateBuffer {
            id,
            offset,
            width,
            height,
            stride,
            ..
        } = q
        {
            // Xwayland can allocate SHM pixmaps for GTK windows too. Only
            // buffers actually committed to the root must match our frame.
            init.init(
                id,
                Buffer {
                    file: file.clone(),
                    offset: offset as u64,
                    root_layout: (width, height) == (SIZE.0.into(), SIZE.1.into())
                        && stride == width * 4
                        && offset >= 0,
                },
            );
        }
    }
);
requests!(wl_surface::WlSurface, (), |state, surface, q, _d, init| {
    match q {
        wl_surface::Request::Attach { buffer, .. } => state.pending = buffer,
        wl_surface::Request::Frame { callback } => state.callbacks.push(init.init(callback, ())),
        wl_surface::Request::Commit => {
            if let Some(buffer) = state.pending.take() {
                let data = buffer.data::<Buffer>().unwrap();
                if !data.root_layout {
                    surface.post_error(0u32, "unexpected Xwayland root buffer layout");
                    return;
                }
                let mut frame = state.frame.lock().unwrap();
                frame.pixels.resize(SIZE.0 as usize * SIZE.1 as usize, 0);
                if let Err(e) = data
                    .file
                    .read_exact_at(bytemuck::cast_slice_mut(&mut frame.pixels), data.offset)
                {
                    surface.post_error(0u32, e.to_string());
                }
                buffer.release();
                if let Some(window) = frame.window.upgrade() {
                    window.request_redraw();
                }
            }
            for callback in state.callbacks.drain(..) {
                callback.done(state.start.elapsed().as_millis() as u32);
            }
        }
        _ => {}
    }
});
