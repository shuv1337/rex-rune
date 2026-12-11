use super::*;
use rune::text::{FontConfig, RichLayoutOptions, TextSystem};
use rune::{Cx, Env, Runtime};

struct Row {
    font: Typography,
    cells: Vec<Cell>,
}

fn view(s: &Row, _: &mut Cx<Row>) -> El {
    let marks = Marks {
        cursor: Some(2),
        selection: Some((4, 5)),
        search: &[(8, 9, false)],
        ..Default::default()
    };
    let metrics = metrics_for(16., &s.font);
    el().size(400., 40.).child(row_pass(
        &s.cells,
        0.,
        RowBg { frame: 0, body: 0 },
        &marks,
        &metrics,
        RowPass::All,
        &TermColors::default(),
    ))
}

fn runs(rt: &Runtime<Row>) -> Vec<(String, f32)> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting)
        .filter_map(|e| e.text.map(|text| (text, e.rect[0])))
        .collect()
}

#[test]
fn ligature_runs_stop_at_styles_cursor_selection_and_search_and_restore_the_plain_frame() {
    let cells = "A->B=>C!=D<=>E"
        .chars()
        .enumerate()
        .map(|(col, ch)| Cell {
            text: ch.to_string(),
            spacer_tail: false,
            explicit_bg: false,
            fg: if col == 12 { 0xffcc33 } else { 0xffffff },
            bg: 0,
            underline_color: None,
            style: Default::default(),
            link: None,
        })
        .collect();
    let config = FontConfig::new()
        .fonts(rune_theme_opencode::FONTS)
        .families("Inter", "IBM Plex Mono")
        .system_fonts(false);
    let mut rt = Runtime::with_text(
        Row {
            font: Typography::default(),
            cells,
        },
        view,
        (400., 40.),
        Env::new(true, 1.),
        TextSystem::with_config(config),
    );
    rt.frame(1. / 60.);
    assert_eq!(runs(&rt), [("A->B=>C!=D<=>E".to_owned(), 0.)]);
    let original_frame = format!("{:?}", rt.instances);

    rt.update(|s, _| s.font.ligatures = true);
    rt.frame(1. / 60.);
    let cell = rune::text::lend(&mut rt.text, || {
        metrics_for(16., &Typography::default()).cell.0
    });
    let expected = [
        ("A-", 0),
        (">", 2),
        ("B", 3),
        ("=>", 4),
        ("C!", 6),
        ("=D", 8),
        ("<=", 10),
        (">", 12),
        ("E", 13),
    ];
    let actual = runs(&rt);
    assert_eq!(actual.len(), expected.len(), "{actual:?}");
    for ((text, x), (expected, col)) in actual.iter().zip(expected) {
        assert_eq!(text, expected);
        assert!((x - col as f32 * cell).abs() <= 0.51, "{text} at {x}");
    }

    rt.update(|s, _| s.font.spacing = 1);
    rt.frame(1. / 60.);
    assert_eq!(runs(&rt).len(), 1, "spacing suspends the saved preference");
    let spaced_frame = format!("{:?}", rt.instances);
    rt.update(|s, _| s.font.ligatures = false);
    rt.frame(1. / 60.);
    assert_eq!(format!("{:?}", rt.instances), spaced_frame);

    rt.update(|s, _| s.font.spacing = 0);
    rt.frame(1. / 60.);
    assert_eq!(format!("{:?}", rt.instances), original_frame);
}

#[test]
fn explicit_ligature_spans_keep_kerning_disabled() {
    let _fonts = rune::text::with_fonts(rune_theme_opencode::FONTS, ("Inter", "IBM Plex Mono"));
    let m = metrics_for(16., &Typography::default());
    assert_eq!(m.style.features, "'liga' 0, 'calt' 0, 'clig' 0, 'kern' 0");
    let span = ligature_span("->", &[], &m).expect("two cells");
    assert_eq!(
        span.span_features(),
        &[(*b"liga", 1), (*b"calt", 1), (*b"clig", 1)]
    );
}

#[test]
#[ignore = "requires REX_TEST_LIGATURE_FONT pointing to a real programming ligature font"]
fn real_ligature_font_shapes_at_exact_cell_advances() {
    let path = std::env::var_os("REX_TEST_LIGATURE_FONT").expect("private font path");
    let family =
        std::env::var("REX_TEST_LIGATURE_FAMILY").unwrap_or_else(|_| "JetBrains Mono".into());
    let mut fonts = TextSystem::with_config(
        FontConfig::new()
            .with_font(std::fs::read(path).unwrap())
            .families("Inter", family)
            .system_fonts(false),
    );
    let config = Typography {
        ligatures: true,
        ..Default::default()
    };
    let m = rune::text::lend(&mut fonts, || metrics_for(16., &config));
    assert!(m.ligatures);
    let mut changed = 0;
    for sample in ["->", "=>", "!=", "===", "www", "<=>", "M->M", "M!=M"] {
        let mut ink = Span::new(0, sample.len());
        ink.color = Some(rgb(0xffffff));
        let spans = &[ink];
        let features = rune::text::lend(&mut fonts, || ligature_span(sample, spans, &m))
            .expect("the same cell advance with ligatures on");
        let off = fonts.layout_rich(sample, spans, m.style, 1., None);
        let on = fonts.layout_rich_styled(
            sample,
            spans,
            &[features],
            m.style,
            1.,
            None,
            RichLayoutOptions::default(),
        );
        let expected = sample.len() as f32 * m.cell.0;
        assert!((on.full_width() - expected).abs() < 0.01, "{sample}");
        let [off, on] = [off, on].map(|layout| {
            let mut ids = Vec::new();
            for line in layout.lines() {
                for run in line.runs() {
                    for cluster in run.visual_clusters() {
                        ids.extend(cluster.glyphs().map(|glyph| glyph.id));
                    }
                }
            }
            ids
        });
        changed += usize::from(off != on);
    }
    assert!(
        changed >= 3,
        "the installed test font must actually shape ligatures"
    );
}
