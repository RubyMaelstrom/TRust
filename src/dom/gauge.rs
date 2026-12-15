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

#[cfg(test)]
mod tests {
    use super::*;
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
