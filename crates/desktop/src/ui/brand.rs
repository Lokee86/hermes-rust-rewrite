//! All three in-app placements share one encoded icon and one renderer identity.
use iced::widget::image::Handle;
use std::sync::LazyLock;

pub(crate) fn brand_icon() -> Handle {
    static ICON: LazyLock<Handle> = LazyLock::new(|| {
        Handle::from_bytes(include_bytes!("../../../../assets/icon.png").as_slice())
    });
    ICON.clone()
}

#[test]
fn brand_icon_reuses_the_same_embedded_image() {
    let first = brand_icon();
    let second = brand_icon();
    assert_eq!(first.id(), second.id());
    let (Handle::Bytes(_, a), Handle::Bytes(_, b)) = (first, second) else {
        panic!("the icon must remain available offline");
    };
    assert_eq!(a.as_ptr(), b.as_ptr());
    let pixels = image::load_from_memory(&a).unwrap();
    assert_eq!((pixels.width(), pixels.height()), (1024, 1024));
}
