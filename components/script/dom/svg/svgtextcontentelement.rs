/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use app_units::Au;
use dom_struct::dom_struct;
use fonts::{FontContext, FontGroup, FontRef, ShapingFlags, ShapingOptions};
use html5ever::{LocalName, Prefix, local_name, ns};
use icu_locale_core::subtags::Language;
use js::context::JSContext;
use layout_api::QueryMsg;
use script_bindings::num::Finite;
use servo_arc::Arc as ServoArc;
use servo_base::text::{Utf16CodeUnits, Utf32CodeUnits};
use style::computed_values::font_variant_position::T as FontVariantPosition;
use style::properties::style_structs::Font;
use style::properties::{LonghandId, PropertyId};
use style::values::computed::font::{
    FontFeatureSettings, FontVariantEastAsian, FontVariantLigatures, FontVariantNumeric,
};
use stylo_dom::ElementState;
use unicode_script::Script;

use crate::dom::bindings::codegen::Bindings::SVGTextContentElementBinding::SVGTextContentElementMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::domrect::DOMRect;
use crate::dom::element::Element;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::dom::text::Text;

#[dom_struct]
pub(crate) struct SVGTextContentElement {
    svggraphicselement: SVGGraphicsElement,
}

struct MeasuredCharExtent {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

struct SvgTextMeasurement {
    total_advance: f64,
    char_extent: Option<MeasuredCharExtent>,
}

fn is_non_rendered_svg_metadata(node: &Node) -> bool {
    node.downcast::<Element>().is_some_and(|el| {
        *el.namespace() == ns!(svg) &&
            matches!(
                el.local_name(),
                &local_name!("title") | &local_name!("desc") | &local_name!("metadata")
            )
    })
}

fn collect_svg_text_recursive(node: &Node, out: &mut String) {
    for child in node.children() {
        if is_non_rendered_svg_metadata(&child) {
            continue;
        }
        if let Some(text) = child.downcast::<Text>() {
            out.push_str(&text.upcast::<CharacterData>().data());
        } else {
            collect_svg_text_recursive(&child, out);
        }
    }
}

fn is_variation_selector(c: char) -> bool {
    matches!(c as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

struct UnshapedRun<'a> {
    font: Option<FontRef>,
    script: Script,
    text: &'a str,
}

fn build_unshaped_runs<'a>(
    font_context: &FontContext,
    font_group: &FontGroup,
    text: &'a str,
    language: Language,
) -> Vec<UnshapedRun<'a>> {
    let mut runs = Vec::new();
    let mut current = UnshapedRun {
        font: None,
        script: Script::Common,
        text: "",
    };
    let mut start = 0;

    for (index, ch) in text.char_indices() {
        let next_char = text[index + ch.len_utf8()..].chars().next();
        let script = Script::from(ch);
        let font = font_group.find_by_codepoint(font_context, ch, next_char, language);

        let compatible = current.script == script &&
            match (&current.font, &font) {
                (Some(a), Some(b)) => *a.identifier() == *b.identifier(),
                (None, None) => true,
                _ => false,
            };

        if !is_variation_selector(ch) && !compatible {
            let prev = std::mem::replace(
                &mut current,
                UnshapedRun {
                    font: font.clone(),
                    script,
                    text: "",
                },
            );
            start = index;
            if !prev.text.is_empty() && prev.font.is_some() {
                runs.push(prev);
            }
        }
        current.text = &text[start..index + ch.len_utf8()];
    }

    if !current.text.is_empty() && current.font.is_some() {
        runs.push(current);
    }
    runs
}

impl SVGTextContentElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGTextContentElement {
        SVGTextContentElement::new_inherited_with_state(
            ElementState::empty(),
            tag_name,
            prefix,
            document,
        )
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGTextContentElement {
        SVGTextContentElement {
            svggraphicselement: SVGGraphicsElement::new_inherited_with_state(
                state, tag_name, prefix, document,
            ),
        }
    }

    fn text_content_for_measurement(&self) -> String {
        let mut text = String::new();
        collect_svg_text_recursive(self.upcast::<Node>(), &mut text);
        text
    }

    fn resolve_font_and_zoom(&self) -> (ServoArc<Font>, f64) {
        let element = self.upcast::<Element>();
        let window = element.owner_window();
        if element.upcast::<Node>().is_connected() && !window.can_skip_reflow_for_style(element) {
            window.layout_reflow_deprecated(QueryMsg::ResolvedStyleQuery(PropertyId::NonCustom(
                LonghandId::FontSize.into(),
            )));
        }
        if let Some(style) = window.resolve_style_without_reflow(element) {
            let zoom = style.effective_zoom.value() as f64;
            let zoom = if zoom > 0.0 && zoom.is_finite() {
                zoom
            } else {
                1.0
            };
            (ServoArc::new(style.get_font().clone()), zoom)
        } else {
            (ServoArc::new(Font::initial_values()), 1.0)
        }
    }

    fn measure_svg_text(&self, text: &str, target_utf32: Option<Utf32CodeUnits>) -> SvgTextMeasurement {
        if text.is_empty() {
            return SvgTextMeasurement {
                total_advance: 0.0,
                char_extent: None,
            };
        }

        let (font_style, zoom) = self.resolve_font_and_zoom();
        let fallback_height = font_style.font_size.computed_size().px() as f64 / zoom;
        let language = font_style._x_lang.0.parse().unwrap_or(Language::UNKNOWN);
        let font_context = self.global().font_context();
        let font_group = font_context.font_group(font_style);
        let runs = build_unshaped_runs(&font_context, &font_group, text, language);

        let mut total_advance = 0.0f64;
        let mut current_char_index = Utf32CodeUnits(0);
        let mut char_extent = None;

        for run in runs {
            let Some(font) = run.font else {
                continue;
            };
            let options = ShapingOptions {
                letter_spacing: Au::new(0),
                word_spacing: Au::new(0),
                script: run.script,
                language,
                flags: ShapingFlags::empty(),
                ligatures: FontVariantLigatures::NORMAL,
                numeric: FontVariantNumeric::NORMAL,
                east_asian: FontVariantEastAsian::NORMAL,
                feature_settings: FontFeatureSettings::normal(),
                position: FontVariantPosition::Normal,
                alternates: Default::default(),
            };
            let shaped = font.shape_text(run.text, &options);
            let metrics = font.metrics();
            let ascent = metrics.ascent.to_f64_px() / zoom;
            let descent = metrics.descent.to_f64_px() / zoom;
            let em_size = metrics.em_size.to_f64_px() / zoom;
            let line_height = (ascent + descent).max(em_size).max(fallback_height);

            if let Some(target) = target_utf32 {
                let mut run_advance = 0.0f64;
                for glyph in shaped.glyphs() {
                    let glyph_chars = glyph.character_count();
                    let glyph_advance = glyph.advance().to_f64_px() / zoom;
                    if char_extent.is_none() &&
                        glyph_chars.0 > 0 &&
                        target >= current_char_index &&
                        target < current_char_index + glyph_chars
                    {
                        let count = glyph_chars.0 as f64;
                        let part_index = (target.0 - current_char_index.0) as f64;
                        let char_width = glyph_advance / count;
                        char_extent = Some(MeasuredCharExtent {
                            x: total_advance + run_advance + char_width * part_index,
                            y: -ascent,
                            width: char_width,
                            height: line_height,
                        });
                    }
                    run_advance += glyph_advance;
                    current_char_index += glyph_chars;
                }
                total_advance += run_advance;
            } else {
                total_advance += shaped
                    .glyphs()
                    .map(|glyph| glyph.advance().to_f64_px() / zoom)
                    .sum::<f64>();
            }
        }

        if target_utf32.is_some() && char_extent.is_none() {
            char_extent = Some(MeasuredCharExtent {
                x: total_advance,
                y: -fallback_height,
                width: 0.0,
                height: fallback_height,
            });
        }

        SvgTextMeasurement {
            total_advance,
            char_extent,
        }
    }
}

impl SVGTextContentElementMethods<crate::DomTypeHolder> for SVGTextContentElement {
    /// <https://svgwg.org/svg2-draft/text.html#__svg__SVGTextContentElement__getNumberOfChars>
    fn GetNumberOfChars(&self) -> i32 {
        let text = self.text_content_for_measurement();
        text.encode_utf16().count().min(i32::MAX as usize) as i32
    }

    /// <https://svgwg.org/svg2-draft/text.html#__svg__SVGTextContentElement__getComputedTextLength>
    fn GetComputedTextLength(&self) -> Finite<f32> {
        let text = self.text_content_for_measurement();
        let measured = self.measure_svg_text(&text, None);
        let len = if measured.total_advance.is_finite() {
            measured.total_advance.max(0.0) as f32
        } else {
            0.0
        };
        Finite::wrap(len)
    }

    /// <https://svgwg.org/svg2-draft/text.html#__svg__SVGTextContentElement__getExtentOfChar>
    fn GetExtentOfChar(&self, cx: &mut JSContext, charnum: u32) -> Fallible<DomRoot<DOMRect>> {
        let text = self.text_content_for_measurement();
        let utf16_len = text.encode_utf16().count();
        if charnum as usize >= utf16_len {
            return Err(Error::IndexSize(None));
        }
        let target_utf32 = Utf16CodeUnits(charnum).to_utf32_code_units_in(&text);
        let measured = self.measure_svg_text(&text, Some(target_utf32));
        let extent = measured.char_extent.unwrap_or(MeasuredCharExtent {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        });
        Ok(DOMRect::new(
            cx,
            &self.global(),
            extent.x,
            extent.y,
            extent.width,
            extent.height,
        ))
    }
}

impl VirtualMethods for SVGTextContentElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }
}
