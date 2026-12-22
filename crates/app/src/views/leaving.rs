//! The views of an account that a window stops showing. They lie over the new ones and fade out;
//! what both accounts have in the same place is left out, so it does not flicker (ADR 0053).

use gpui_kit::*;

/// How far the fade is, and what the new views already show in the same place.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Leaving {
    pub opacity: f32,
    pub kept: Kept,
}

/// The parts that change at once and take no part in the fade.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct Kept {
    pub list_header: bool,
    pub quick_views: bool,
    pub page_header: bool,
    pub composer: bool,
}

/// Two layers of the same size. The lower one is on top for the eye only: clicks and hovers go
/// to `shown`.
pub(crate) struct LeavingLayers {
    leaving: AnyElement,
    shown: AnyElement,
}

impl LeavingLayers {
    /// Both elements fill the parent. `shown` has to occlude.
    pub(crate) fn new(leaving: impl IntoElement, shown: impl IntoElement) -> LeavingLayers {
        LeavingLayers {
            leaving: leaving.into_any_element(),
            shown: shown.into_any_element(),
        }
    }
}

impl Element for LeavingLayers {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let layers = [
            self.leaving.request_layout(window, cx),
            self.shown.request_layout(window, cx),
        ];
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, layers, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.leaving.prepaint(window, cx);
        self.shown.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.shown.paint(window, cx);
        self.leaving.paint(window, cx);
    }
}

impl IntoElement for LeavingLayers {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}
