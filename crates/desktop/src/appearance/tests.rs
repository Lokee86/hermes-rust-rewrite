use super::*;

fn rgb(value: u32) -> Color {
    Color::from_rgb8((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

#[test]
fn appearance_marks_only_the_selected_accent_and_background_swatch() {
    crate::interaction_tests::isolated_ui_test(|| {
        use crate::shell_art::{Accent, Ground};
        let (mut app, _) = Mercury::new();
        let _ = app.update(Message::PortalAccent(Accent::Green));
        let _ = app.update(Message::PortalBackground(Ground::Espresso));
        let palette = ui::palette(app.dark);

        for choice in [Accent::Green, Accent::Blue] {
            let style = preset_swatch_style(choice.fill(), choice, crate::shell_art::accent(), palette);
            let expected = if choice == Accent::Green { palette.foreground } else { palette.ink(0.18) };
            assert_eq!(style.border.color, expected, "accent swatch {choice:?}");
        }
        for choice in [Ground::Espresso, Ground::Slate] {
            let fill = choice.colors(app.dark).base;
            let style = preset_swatch_style(fill, choice, crate::shell_art::chosen_ground(), palette);
            let expected = if choice == Ground::Espresso { palette.foreground } else { palette.ink(0.18) };
            assert_eq!(style.border.color, expected, "background swatch {choice:?}");
        }
    });
}

#[test]
fn single_palette_themes_have_the_stock_light_preview() {
    // Expected bytes from stock 0284ce17 `synthLightColors`, including its
    // rounding, rather than the dark foreground on a white native surface.
    for (skin, sidebar, secondary, muted, accent, border) in [
        (
            Skin::Midnight,
            0xf4f4f9,
            0xf3f2fd,
            0x706e83,
            0x8b80e8,
            0xdeddee,
        ),
        (
            Skin::Ember,
            0xf8f3ef,
            0xfbf1e8,
            0x7d6c62,
            0xd97316,
            0xe9dbd1,
        ),
        (Skin::Mono, 0xf5f5f5, 0xf5f5f5, 0x737377, 0x9a9a9a, 0xe1e1e3),
        (
            Skin::Cyberpunk,
            0xeefaf1,
            0xe6ffec,
            0x5a8368,
            0x00ff41,
            0xcbefd7,
        ),
        (
            Skin::Slate,
            0xf2f6fa,
            0xeef6ff,
            0x687487,
            0x58a6ff,
            0xd7e2f1,
        ),
    ] {
        let preview = palette_for(skin, false);
        assert_eq!(preview.background, Color::WHITE, "{skin:?} background");
        assert_eq!(preview.foreground, rgb(0x161616), "{skin:?} text");
        assert_eq!(preview.card, Color::WHITE, "{skin:?} card");
        assert_eq!(preview.sidebar, rgb(sidebar), "{skin:?} sidebar");
        assert_eq!(preview.secondary, rgb(secondary), "{skin:?} secondary");
        assert_eq!(preview.muted, rgb(muted), "{skin:?} muted text");
        assert_eq!(preview.accent, rgb(accent), "{skin:?} accent");
        assert_eq!(preview.border, rgb(border), "{skin:?} border");
    }
}

#[test]
fn existing_light_and_dark_palettes_are_preserved() {
    for (skin, light_background, light_foreground, dark_background, dark_foreground) in [
        (Skin::Nous, 0xffffff, 0x1f2328, 0x0d1117, 0xe6edf3),
        (Skin::Github, 0xffffff, 0x1f2328, 0x0d1117, 0xe6edf3),
        (Skin::Catppuccin, 0xeff1f5, 0x4c4f69, 0x1e1e2e, 0xcdd6f4),
        (Skin::Everforest, 0xfdf6e3, 0x5c6a72, 0x2d353b, 0xd3c6aa),
        (Skin::Solarized, 0xfdf6e3, 0x1f1f1f, 0x002b36, 0x839496),
        (Skin::NousAlt, 0xf8faff, 0x17171a, 0x0d2f86, 0xffe6cb),
    ] {
        let light = palette_for(skin, false);
        assert_eq!(
            light.background,
            rgb(light_background),
            "{skin:?} light background"
        );
        assert_eq!(
            light.foreground,
            rgb(light_foreground),
            "{skin:?} light text"
        );
        let dark = palette_for(skin, true);
        assert_eq!(
            dark.background,
            rgb(dark_background),
            "{skin:?} dark background"
        );
        assert_eq!(dark.foreground, rgb(dark_foreground), "{skin:?} dark text");
    }
    for (skin, background, foreground) in [
        (Skin::Midnight, 0x08081c, 0xddd6ff),
        (Skin::Ember, 0x160800, 0xffd8b0),
        (Skin::Mono, 0x0e0e0e, 0xeaeaea),
        (Skin::Cyberpunk, 0x000a00, 0x00ff41),
        (Skin::Slate, 0x0d1117, 0xc9d1d9),
    ] {
        let dark = palette_for(skin, true);
        assert_eq!(dark.background, rgb(background), "{skin:?} dark background");
        assert_eq!(dark.foreground, rgb(foreground), "{skin:?} dark text");
    }
}

#[test]
fn saved_theme_modes_and_system_changes_repaint_the_selected_brightness() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_path_buf();
        for skin in Skin::ALL {
            let _ = app.update(Message::Appearance(Action::Skin(skin)));
            for (mode, expected) in [
                (Mode::Light, [false, false, false]),
                (Mode::Dark, [true, true, true]),
                (Mode::System, [false, true, false]),
            ] {
                let _ = app.update(Message::Appearance(Action::Mode(mode)));
                // Cold startup loads the same saved state before the OS theme arrives.
                app.appearance = State::load(&root);
                assert_eq!(app.appearance.preferences.skin, skin);
                assert_eq!(app.appearance.preferences.mode, mode);
                for (system, dark) in [
                    iced::theme::Mode::Light,
                    iced::theme::Mode::Dark,
                    iced::theme::Mode::Light,
                ]
                .into_iter()
                .zip(expected)
                {
                    let _ = app.update(Message::SystemTheme(system));
                    assert_eq!(app.dark, dark, "{skin:?} / {mode:?} / {system:?}");
                    let rendered = ui::palette(app.dark);
                    assert_eq!(
                        rendered.background,
                        if dark {
                            crate::shell_art::roles::NAVY_STAGE
                        } else {
                            rgb(0xfafafa)
                        },
                        "{skin:?} / {mode:?} surface",
                    );
                    assert_eq!(
                        rendered.foreground,
                        palette_for(skin, dark).foreground,
                        "{skin:?} / {mode:?} preview and text agree",
                    );
                }
            }
        }
    });
}

#[test]
fn appearance_switches_between_the_current_and_classic_layouts() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        assert!(app.artwork.is_some(), "the current layout is the default");
        let texts = |element| crate::interaction_tests::element_texts(element);
        assert!(texts(super::view(&app)).iter().any(|line| line == "Classic"), "Appearance offers the layouts");
        assert!(!texts(super::make_it_yours(&app)).iter().any(|line| line == "Classic"), "onboarding keeps its own panel");
        let _ = app.update(Message::PortalLayout { classic: true });
        assert_eq!(app.artwork, None, "the classic layout draws no artwork");
        let (reopened, _) = Mercury::new();
        assert_eq!(reopened.artwork, None, "the classic layout is remembered");

        let _ = app.update(Message::PortalArtwork(crate::shell_art::Artwork::Ascend));
        assert_eq!(app.artwork, Some(crate::shell_art::Artwork::Ascend), "an artwork returns to the current layout");
        let (reopened, _) = Mercury::new();
        assert!(reopened.artwork.is_some());

        let _ = app.update(Message::PortalLayout { classic: true });
        let _ = app.update(Message::PortalLayout { classic: false });
        assert_eq!(app.artwork, Some(crate::shell_art::Artwork::Ascend), "the chosen artwork comes back");
    });
}

#[test]
fn only_the_showing_layout_is_tinted() {
    let theme = iced::Theme::Light;
    let active = iced::widget::button::Status::Active;
    let tinted = super::layout_style(true)(&theme, active).background;
    assert_eq!(tinted, Some(Color { a: 0.1, ..theme.palette().primary }.into()));
    assert_eq!(super::layout_style(false)(&theme, active).background, iced::widget::button::text(&theme, active).background);
    // Only the button for the layout showing is tinted.
    assert!(super::layout_showing(false, false) && super::layout_showing(true, true));
    assert!(!super::layout_showing(true, false) && !super::layout_showing(false, true));
}

#[test]
fn text_outside_the_bundled_fonts_falls_back_to_system_fonts() {
    // Mona Sans has no CJK, Cyrillic or Arabic glyphs. Basic shaping never looks past the chosen
    // font, so such text would render as empty boxes. The default must choose per string: cheap
    // shaping for ASCII, shaping with font fallback for anything else.
    assert_eq!(iced::widget::text::Shaping::default(), iced::widget::text::Shaping::Auto);
}

#[test]
fn language_choices_keep_their_own_names_and_localize_system_default() {
    for (language, system, mode) in [
        (Language::English, "System default", "System"),
        (Language::Simplified, "系统默认", "跟随系统"),
        (Language::Traditional, "系統預設", "跟隨系統"),
    ] {
        i18n::activate(Some(language));
        assert_eq!(InterfaceLanguage(None).to_string(), system);
        assert_eq!(Mode::System.to_string(), mode);
        assert_eq!(InterfaceLanguage(Some(Language::English)).to_string(), "English");
        assert_eq!(InterfaceLanguage(Some(Language::Simplified)).to_string(), "简体中文");
        assert_eq!(InterfaceLanguage(Some(Language::Traditional)).to_string(), "繁體中文");
    }
}

#[test]
fn regional_fonts_follow_the_ui_language_unless_the_user_chose_a_font() {
    crate::interaction_tests::isolated_ui_test(|| {
        use iced::advanced::graphics::text::font_system;
        // Give the isolated font database both family names even on CI without CJK fonts.
        // Actual glyph coverage is checked separately with installed fonts.
        {
            let mut system = font_system().write().unwrap();
            let db = system.raw().db_mut();
            db.load_font_data(UI_FONT_FILES[0].to_vec());
            let face = db.faces().next().unwrap().clone();
            for name in ["Microsoft YaHei UI", "Microsoft JhengHei UI"] {
                let mut alias = face.clone();
                alias.families[0].0 = name.to_owned();
                db.push_face_info(alias);
            }
        }
        let mut state = State::default();
        for (language, expected) in [
            (Language::Simplified, Font::with_name("Microsoft YaHei UI")),
            (Language::Traditional, Font::with_name("Microsoft JhengHei UI")),
            (Language::English, UI_FONT),
        ] {
            state.preferences.language = InterfaceLanguage(Some(language));
            state.preferences.font_family.clear();
            state.activate();
            assert_eq!(font(), expected);
            state.preferences.font_family = "monospace".into();
            state.activate();
            assert_eq!(font(), Font::MONOSPACE);
        }
    });
}

#[test]
fn installed_chinese_ui_fonts_shape_both_scripts_without_missing_glyphs() {
    use crate::i18n::Language;
    use iced::advanced::graphics::text::{cosmic_text::{Attrs, Buffer, Family, Metrics, Shaping}, font_system};

    assert_eq!(chinese_font(Language::English), None);
    for (language, sample) in [(Language::Simplified, "简体中文，设置。"), (Language::Traditional, "繁體中文，設定。")] {
        // CI hosts without an installed regional font still use Iced's regular fallback.
        let Some(font) = chinese_font(language) else { continue };
        let iced::font::Family::Name(name) = font.family else { panic!("expected a named family") };
        let mut system = font_system().write().unwrap();
        let fonts = system.raw();
        let mut buffer = Buffer::new(fonts, Metrics::new(14., 20.));
        buffer.set_text(fonts, sample, &Attrs::new().family(Family::Name(name)), Shaping::Advanced, None);
        buffer.shape_until_scroll(fonts, false);
        let glyphs: Vec<_> = buffer.layout_runs().flat_map(|run| run.glyphs).collect();
        assert!(!glyphs.is_empty() && glyphs.iter().all(|glyph| glyph.glyph_id != 0), "{name}: {sample}");
    }
}

#[test]
fn zoom_steps_the_offered_ui_scales_and_clamps_at_both_ends() {
    for (current, larger, expected) in [
        (90, true, 100),
        (100, true, 110),
        (125, true, 150),
        (150, true, 175),
        (175, true, 175),
        (175, false, 150),
        (125, false, 110),
        (110, false, 100),
        (100, false, 90),
        (90, false, 90),
        (113, true, 125),
        (113, false, 110),
    ] {
        assert_eq!(zoom_step(current, larger), expected, "{current} larger={larger}");
    }
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_path_buf();
        let _ = app.update(Message::Appearance(Action::UiScale(90)));
        for expected in [100, 110, 125, 150, 175, 175] {
            let _ = app.update(Message::Appearance(Action::Zoom(true)));
            assert_eq!(app.appearance.preferences.ui_scale, expected);
        }
        for expected in [150, 125, 110, 100, 90, 90] {
            let _ = app.update(Message::Appearance(Action::Zoom(false)));
            assert_eq!(app.appearance.preferences.ui_scale, expected);
        }
        assert_eq!(State::load(&root).preferences.ui_scale, 90, "the last step is saved");
        let _ = app.update(Message::Appearance(Action::UiScale(150)));
        let _ = app.update(Message::Appearance(Action::ZoomReset));
        assert_eq!(app.appearance.preferences.ui_scale, 100);
        assert_eq!(State::load(&root).preferences.ui_scale, 100, "reset returns to 100%");
    });
}
