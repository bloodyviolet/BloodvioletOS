//! Wayland subsurface roles and parent-committed stacking and position.
use super::{
    scene::{parent, with_surface, Child, Placement, Stack, MAX_DEPTH},
    wl_subcompositor, wl_surface, Client, ClientId, Compositor, DataInit, Dispatch, DisplayHandle,
    Resource, Weak,
};
use wayland_server::protocol::wl_subsurface;

pub(super) struct Subsurface(Weak<wl_surface::WlSurface>);

impl Dispatch<wl_subcompositor::WlSubcompositor, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_subcompositor::WlSubcompositor,
        request: wl_subcompositor::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let wl_subcompositor::Request::GetSubsurface {
            id,
            surface,
            parent: owner,
        } = request
        else {
            return;
        };
        if !with_surface(&surface, |state| {
            state.role.is_none() && state.child.is_none() && !state.cursor_role
        })
        .unwrap_or(false)
        {
            init.post_error(
                id,
                wl_subcompositor::Error::BadSurface,
                "surface already has a role",
            );
            return;
        }
        let mut ancestor = Some(owner.clone());
        for _ in 0..MAX_DEPTH - 1 {
            let Some(current) = ancestor.take() else {
                break;
            };
            if current.id() == surface.id() {
                init.post_error(
                    id,
                    wl_subcompositor::Error::BadParent,
                    "subsurface would introduce a cycle",
                );
                return;
            }
            ancestor = parent(&current);
        }
        if ancestor.is_some() {
            init.post_error(
                id,
                wl_subcompositor::Error::BadParent,
                "surface tree exceeds compositor depth",
            );
            return;
        }
        init.init(id, Subsurface(surface.downgrade()));
        with_surface(&surface, |state| {
            state.was_subsurface = true;
            state.child = Some(Child {
                parent: owner.downgrade(),
                sync: true,
            });
        });
        with_surface(&owner, |state| {
            state.next_stack.push(Some(Placement {
                surface: surface.downgrade(),
                position: (0, 0),
            }));
        });
    }
}

fn place(
    stack: &mut Stack,
    owner: &wl_surface::WlSurface,
    surface: &wl_surface::WlSurface,
    sibling: &wl_surface::WlSurface,
    above: bool,
) -> bool {
    let Some(from) = stack.iter().position(|item| {
        item.as_ref()
            .is_some_and(|child| child.surface.id() == surface.id())
    }) else {
        return false;
    };
    let Some(target) = stack.iter().position(|item| {
        item.as_ref()
            .map_or_else(|| owner.id(), |child| child.surface.id())
            == sibling.id()
    }) else {
        return false;
    };
    if from == target {
        return false;
    }
    let element = stack.remove(from);
    let target = target - usize::from(from < target);
    stack.insert(target + usize::from(above), element);
    true
}

impl Dispatch<wl_subsurface::WlSubsurface, Subsurface> for Compositor {
    fn request(
        compositor: &mut Self,
        _: &Client,
        object: &wl_subsurface::WlSubsurface,
        request: wl_subsurface::Request,
        data: &Subsurface,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use wl_subsurface::Request;
        let Ok(surface) = data.0.upgrade() else {
            return;
        };
        let Some(owner) = parent(&surface) else {
            return;
        };
        match request {
            Request::SetPosition { x, y } => {
                with_surface(&owner, |state| {
                    if let Some(child) = state
                        .next_stack
                        .iter_mut()
                        .flatten()
                        .find(|child| child.surface.id() == surface.id())
                    {
                        child.position = (x, y);
                    }
                });
            }
            Request::PlaceAbove { ref sibling } | Request::PlaceBelow { ref sibling } => {
                let above = matches!(request, Request::PlaceAbove { .. });
                let placed = with_surface(&owner, |state| {
                    place(&mut state.next_stack, &owner, &surface, sibling, above)
                });
                if placed != Some(true) {
                    object.post_error(
                        wl_subsurface::Error::BadSurface,
                        "reference must be the parent or a sibling",
                    );
                }
            }
            Request::SetSync | Request::SetDesync => {
                let sync = matches!(request, Request::SetSync);
                with_surface(&surface, |state| {
                    if let Some(child) = state.child.as_mut() {
                        child.sync = sync;
                    }
                });
                if !sync {
                    compositor.desynchronize(&surface);
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        compositor: &mut Self,
        _: ClientId,
        _: &wl_subsurface::WlSubsurface,
        data: &Subsurface,
    ) {
        let Ok(surface) = data.0.upgrade() else {
            return;
        };
        if let Some(owner) = parent(&surface) {
            compositor.remove_child(&surface, &owner);
        }
        with_surface(&surface, |state| {
            state.child = None;
            state.unmap();
        });
    }
}

impl Compositor {
    pub(super) fn remove_child(
        &mut self,
        child: &wl_surface::WlSurface,
        owner: &wl_surface::WlSurface,
    ) {
        let id = child.id();
        let keep =
            |item: &Option<Placement>| item.as_ref().is_none_or(|child| child.surface.id() != id);
        with_surface(owner, |state| {
            state.stack.retain(keep);
            state.next_stack.retain(keep);
            if let Some(stack) = &mut state.cached_stack {
                stack.retain(keep);
            }
        });
        self.redraw_parent(owner);
    }
}
