//! Native numeric values for HTML #the-progress-element and
//! #the-meter-element. These are the same points exposed by the IDL
//! getters, including prefix parsing and the order of the clamps.

use super::{Dom, NodeId};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Gauge {
    pub min: f64,
    pub max: f64,
    /// An indeterminate progress bar has no current value.
    pub value: Option<f64>,
    pub meter: Option<MeterPoints>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MeterPoints {
    pub low: f64,
    pub high: f64,
    pub optimum: f64,
}

impl Dom {
    pub(crate) fn gauge(&self, node: NodeId) -> Option<Gauge> {
        if !self.is_html_element(node) {
            return None;
        }
        let read = |key| {
            self.get_attribute_ns(node, None, key)
                .and_then(crate::input::parse_number)
        };
        match self.tag_name(node)? {
            "progress" => {
                let max = read("max").filter(|n| *n > 0.).unwrap_or(1.);
                let value = self
                    .get_attribute_ns(node, None, "value")
                    .map(|s| crate::input::parse_number(s).unwrap_or(0.).clamp(0., max));
                Some(Gauge {
                    min: 0.,
                    max,
                    value,
                    meter: None,
                })
            }
            "meter" => {
                let min = read("min").unwrap_or(0.);
                let max = read("max").unwrap_or(1.).max(min);
                let value = read("value").unwrap_or(0.).clamp(min, max);
                let low = read("low").unwrap_or(min).clamp(min, max);
                let high = read("high").unwrap_or(max).clamp(low, max);
                let optimum = read("optimum")
                    .unwrap_or_else(|| min.midpoint(max))
                    .clamp(min, max);
                Some(Gauge {
                    min,
                    max,
                    value: Some(value),
                    meter: Some(MeterPoints { low, high, optimum }),
                })
            }
            _ => None,
        }
    }
}

/// HTML #the-meter-element. Keep the UA's region decision independent
/// of the backend palette and the control's graphical resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Indication {
    Progress,
    Indeterminate,
    Optimum,
    Suboptimal,
    EvenLessGood,
}

impl Gauge {
    pub(crate) fn indication(self) -> Indication {
        let Some(value) = self.value else {
            return Indication::Indeterminate;
        };
        let Some(MeterPoints { low, high, optimum }) = self.meter else {
            return Indication::Progress;
        };
        if optimum < low {
            if value <= low {
                Indication::Optimum
            } else if value <= high {
                Indication::Suboptimal
            } else {
                Indication::EvenLessGood
            }
        } else if optimum > high {
            if value >= high {
                Indication::Optimum
            } else if value >= low {
                Indication::Suboptimal
            } else {
                Indication::EvenLessGood
            }
        } else if (low..=high).contains(&value) {
            Indication::Optimum
        } else {
            Indication::Suboptimal
        }
    }

    /// HTML #dom-progress-position and #concept-meter-actual. The difference
    /// between two finite endpoints can exceed f64::MAX. Rescaling only in
    /// that case also keeps tiny positive progress maxima usable.
    pub(crate) fn fraction(self) -> f32 {
        let Some(value) = self.value else { return 0. };
        if self.min >= self.max || value <= self.min {
            return 0.;
        }
        if value >= self.max {
            return 1.;
        }
        let span = self.max - self.min;
        let fraction = if span.is_finite() {
            (value - self.min) / span
        } else {
            (value * 0.5 - self.min * 0.5) / (self.max * 0.5 - self.min * 0.5)
        };
        fraction.clamp(0., 1.) as f32
    }
}

impl Dom {
    // CSS UI 4 #appearance-disabling-properties. A single lookup of the
    // winning declarations avoids probing dozens of longhands for every
    // unstyled progress element. Revert has already rolled back the layer.
    pub(crate) fn native_gauge(&self, id: NodeId) -> bool {
        if self
            .computed_value_resolved(id, "appearance")
            .is_some_and(|v| v == "none" || v == "base")
        {
            return false;
        }
        !self.cascaded_maps(id).elem.iter().any(|(name, value)| {
            (matches!(
                &**name,
                "background-color"
                    | "background-image"
                    | "background-attachment"
                    | "background-position"
                    | "background-position-x"
                    | "background-position-y"
                    | "background-clip"
                    | "background-origin"
                    | "background-size"
            ) || (name.starts_with("border-")
                && (name.ends_with("-color")
                    || name.ends_with("-style")
                    || name.ends_with("-width")
                    || name.ends_with("-radius")
                    || name.starts_with("border-image-"))))
                && !matches!(
                    super::resolved_wide_keyword(value),
                    Some(super::WideKeyword::Revert)
                )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gauge_regions_cover_thresholds_missing_values_and_extreme_ranges() {
        let dom = Dom::parse_document(
            "<progress id=p></progress><progress id=i value=oops></progress>
            <meter id=m min=-1e308 max=1e308 value=0></meter><meter id=z min=2 max=1></meter>
            <progress id=s value=1e-300 max=4e-300></progress>",
        );
        let gauge = |id| dom.gauge(dom.get_by_id(id).unwrap()).unwrap();
        assert_eq!(
            dom.cssom_resolved_value(dom.get_by_id("p").unwrap(), "vertical-align")
                .as_deref(),
            Some("-3.2px")
        );
        use Indication::*;
        assert_eq!(gauge("p").indication(), Indeterminate);
        assert_eq!(gauge("i").indication(), Progress);
        assert_eq!(gauge("m").fraction(), 0.5);
        assert_eq!(gauge("z").fraction(), 0.);
        assert_eq!(gauge("s").fraction(), 0.25);
        for (optimum, expected) in [
            (1., [Optimum, Optimum, Suboptimal, Suboptimal, EvenLessGood]),
            (2., [Suboptimal, Optimum, Optimum, Optimum, Suboptimal]),
            (4., [Suboptimal, Optimum, Optimum, Optimum, Suboptimal]),
            (5., [EvenLessGood, Suboptimal, Suboptimal, Optimum, Optimum]),
        ] {
            let states = [1., 2., 3., 4., 5.].map(|v| {
                Gauge {
                    min: 0.,
                    max: 6.,
                    value: Some(v),
                    meter: Some(MeterPoints {
                        low: 2.,
                        high: 4.,
                        optimum,
                    }),
                }
                .indication()
            });
            assert_eq!(states, expected, "optimum {optimum}");
        }
    }

    #[test]
    fn native_gauge_points_are_ordered_and_indeterminate_progress_has_no_value() {
        let dom = Dom::parse_document(
            "<progress id=p></progress><progress id=q max='3px' value='+9'></progress>
        <meter id=m min=2 max=12 low=8 high=0 optimum=14 value=0></meter>
        <meter id=n min=1e308 max=1.6e308></meter>",
        );
        let gauge = |id| dom.gauge(dom.get_by_id(id).unwrap()).unwrap();
        assert_eq!(gauge("p").value, None);
        assert_eq!(gauge("q").value, Some(3.));
        assert_eq!(
            gauge("m"),
            Gauge {
                min: 2.,
                max: 12.,
                value: Some(2.),
                meter: Some(MeterPoints {
                    low: 8.,
                    high: 8.,
                    optimum: 12.
                })
            }
        );
        assert_eq!(gauge("n").meter.unwrap().optimum, 1.3e308);
    }
}
