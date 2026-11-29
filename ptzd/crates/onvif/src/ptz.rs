//! PTZ service (ver20/ptz/wsdl). Plan §3 rows: GetConfigurationOptions,
//! GetServiceCapabilities, GetStatus, GetPresets, GotoPreset, ContinuousMove,
//! Stop, RelativeMove (FOV), AbsoluteMove, GetNodes; plus SetPreset,
//! RemovePreset, GetNode.

use crate::device::Ctx;
use crate::media::{lens_arg, ptz_config_token, LENSES, PTZ_NODE_TOKEN};
use crate::soap::*;
use crate::xml::Node;
use ptzd_core::{Lens, PtzError};

/// ONVIF core spec pre-defined PanTilt spaces. Frigate detects FOV support by
/// the substring "TranslationSpaceFov" (onvif.py:335).
pub const SPACE_FOV: &str = "http://www.onvif.org/ver10/tptz/PanTiltSpaces/TranslationSpaceFov";
pub const SPACE_VEL: &str = "http://www.onvif.org/ver10/tptz/PanTiltSpaces/VelocityGenericSpace";
pub const SPACE_ABS: &str = "http://www.onvif.org/ver10/tptz/PanTiltSpaces/PositionGenericSpace";
/// Zoom spaces (tele only). Frigate's relative zoom needs the substring
/// "TranslationGenericSpace" (onvif.py:393-412).
pub const SPACE_ZOOM_ABS: &str = "http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionGenericSpace";
pub const SPACE_ZOOM_REL: &str = "http://www.onvif.org/ver10/tptz/ZoomSpaces/TranslationGenericSpace";
pub const SPACE_ZOOM_VEL: &str = "http://www.onvif.org/ver10/tptz/ZoomSpaces/VelocityGenericSpace";

fn map_err(e: PtzError) -> Fault {
    match e {
        PtzError::InvalidArg(s) => Fault::invalid_arg(s),
        PtzError::NoSuchPreset(s) => {
            Fault::sender(&["InvalidArgVal", "NoToken"], format!("no such preset: {s}"))
        }
        PtzError::NotReady(s) => Fault::receiver(&["Action"], format!("not ready: {s}")),
        PtzError::Hw(e) => Fault::receiver(&["Action"], format!("hardware: {e}")),
    }
}

pub fn handle(c: &Ctx, op: &Node) -> Result<String, Fault> {
    let ptz = &*c.sh.ptz;
    match op.name.as_str() {
        // Plan §3: MoveStatus="true" (onvif.py:975 reads it, autotrack.py:353-361 gates on it).
        "GetServiceCapabilities" => Ok("<tptz:GetServiceCapabilitiesResponse>\
<tptz:Capabilities MoveStatus=\"true\" StatusPosition=\"true\" EFlip=\"false\" \
Reverse=\"false\" GetCompatibleConfigurations=\"false\"/></tptz:GetServiceCapabilitiesResponse>"
            .to_string()),
        "GetNodes" => Ok(format!("<tptz:GetNodesResponse>{}</tptz:GetNodesResponse>", node_xml(c))),
        "GetNode" => Ok(format!("<tptz:GetNodeResponse>{}</tptz:GetNodeResponse>", node_xml(c))),
        "GetConfigurationOptions" => {
            // ConfigurationToken is optional in practice; unknown tokens fault.
            if let Some(t) = op.child_text("ConfigurationToken") {
                if !t.is_empty() && !LENSES.iter().any(|l| ptz_config_token(*l) == t) {
                    return Err(Fault::sender(
                        &["InvalidArgVal", "NoConfig"],
                        format!("no such PTZ configuration: {t:?}"),
                    ));
                }
            }
            Ok(config_options(c, op.child_text("ConfigurationToken")))
        }
        "GetStatus" => {
            let lens = lens_arg(op)?;
            let s = ptz.status();
            // Zoom only on tele; a missing MoveStatus.Zoom counts as IDLE in
            // Frigate (onvif.py:1023).
            let (zpos, zmove) = match (lens, s.zoom) {
                (Lens::Tele, Some(z)) => (
                    format!("<tt:Zoom x=\"{}\" space=\"{SPACE_ZOOM_ABS}\"/>", fin(z)),
                    format!("<tt:Zoom>{}</tt:Zoom>", if s.zoom_moving { "MOVING" } else { "IDLE" }),
                ),
                _ => (String::new(), String::new()),
            };
            // Position.PanTilt must always be present: Frigate dereferences it
            // unguarded (onvif.py:385, plan §3 hard requirements).
            Ok(format!(
                "<tptz:GetStatusResponse><tptz:PTZStatus><tt:Position>\
<tt:PanTilt x=\"{}\" y=\"{}\" space=\"{SPACE_ABS}\"/>{zpos}</tt:Position>\
<tt:MoveStatus><tt:PanTilt>{}</tt:PanTilt>{zmove}</tt:MoveStatus>\
<tt:UtcTime>{}</tt:UtcTime></tptz:PTZStatus></tptz:GetStatusResponse>",
                fin(s.pan),
                fin(s.tilt),
                if s.moving { "MOVING" } else { "IDLE" },
                utc_iso()
            ))
        }
        "GetPresets" => {
            let lens = lens_arg(op)?;
            let mut o = String::from("<tptz:GetPresetsResponse>");
            for p in ptz.presets() {
                let z = match (lens, p.zoom) {
                    (Lens::Tele, Some(z)) => format!("<tt:Zoom x=\"{}\" space=\"{SPACE_ZOOM_ABS}\"/>", fin(z)),
                    _ => String::new(),
                };
                o += &format!(
                    "<tptz:Preset token=\"{}\"><tt:Name>{}</tt:Name><tt:PTZPosition>\
<tt:PanTilt x=\"{}\" y=\"{}\" space=\"{SPACE_ABS}\"/>{z}</tt:PTZPosition></tptz:Preset>",
                    esc(&p.token),
                    esc(&p.name),
                    fin(p.pan),
                    fin(p.tilt)
                );
            }
            Ok(o + "</tptz:GetPresetsResponse>")
        }
        "GotoPreset" => {
            lens_arg(op)?;
            let t = op
                .child_text("PresetToken")
                .filter(|t| !t.is_empty())
                .ok_or_else(|| Fault::invalid_arg("PresetToken missing"))?;
            ptz.goto_preset(t).map_err(map_err)?;
            Ok("<tptz:GotoPresetResponse/>".into())
        }
        "SetPreset" => {
            lens_arg(op)?;
            let name = op.child_text("PresetName").filter(|s| !s.is_empty());
            let tok = op.child_text("PresetToken").filter(|s| !s.is_empty());
            let t = ptz.set_preset(name, tok).map_err(map_err)?;
            Ok(format!(
                "<tptz:SetPresetResponse><tptz:PresetToken>{}</tptz:PresetToken></tptz:SetPresetResponse>",
                esc(&t)
            ))
        }
        "RemovePreset" => {
            lens_arg(op)?;
            let t = op
                .child_text("PresetToken")
                .filter(|t| !t.is_empty())
                .ok_or_else(|| Fault::invalid_arg("PresetToken missing"))?;
            ptz.remove_preset(t).map_err(map_err)?;
            Ok("<tptz:RemovePresetResponse/>".into())
        }
        "ContinuousMove" => {
            let lens = lens_arg(op)?;
            let vel = op.child("Velocity");
            let pt = vel.and_then(|v| v.child("PanTilt"));
            let zoom = vel.and_then(|v| v.child("Zoom"));
            if pt.is_none() && zoom.is_none() {
                return Err(Fault::invalid_arg("Velocity/PanTilt or Velocity/Zoom missing"));
            }
            // Frigate sends no Timeout for the UI MOVE_* (onvif.py:574-610).
            let timeout = match op.child_text("Timeout").filter(|t| !t.is_empty()) {
                None => None,
                Some(t) => Some(
                    parse_duration(t)
                        .ok_or_else(|| Fault::invalid_arg(format!("bad Timeout duration: {t:?}")))?,
                ),
            };
            // Frigate's zoom buttons send Velocity/Zoom alone (onvif.py:715-733).
            let zv = match zoom {
                Some(z) => {
                    zoom_ok(c, lens)?;
                    check_space(z, "VelocityGenericSpace")?;
                    Some(zoom_x(z, -1.0)?)
                }
                None => None,
            };
            if let Some(pt) = pt {
                check_space(pt, "VelocityGenericSpace")?;
                let (x, y) = xy_unit(pt)?;
                ptz.continuous_move(x, y, timeout).map_err(map_err)?;
            }
            if let Some(v) = zv {
                ptz.zoom_continuous(v, timeout).map_err(map_err)?;
            }
            Ok("<tptz:ContinuousMoveResponse/>".into())
        }
        "Stop" => {
            lens_arg(op)?;
            // Frigate sends PanTilt=true Zoom=true (onvif.py:550-557). Absent
            // means true; PanTilt=true stops both motors and any zoom.
            let off = |n: &str| op.child_text(n).is_some_and(|t| t.trim() == "false" || t.trim() == "0");
            if !off("Zoom") {
                ptz.zoom_stop();
            }
            if !off("PanTilt") {
                ptz.stop().map_err(map_err)?;
            }
            Ok("<tptz:StopResponse/>".into())
        }
        "RelativeMove" => {
            let lens = lens_arg(op)?;
            if let Some(t) = c.sh.cfg.tracker_profile {
                if t != lens {
                    return Err(Fault::sender(
                        &["InvalidArgVal"],
                        format!(
                            "RelativeMove is only accepted on profile {:?} (one head, one tracker)",
                            t.token()
                        ),
                    ));
                }
            }
            let tr = op.child("Translation");
            let pt = tr.and_then(|v| v.child("PanTilt"));
            let zoom = tr.and_then(|v| v.child("Zoom"));
            if pt.is_none() && zoom.is_none() {
                return Err(Fault::invalid_arg("Translation/PanTilt or Translation/Zoom missing"));
            }
            // Frigate sends both in one request (onvif.py:612-690).
            let dz = match zoom {
                // Relative zoom off: a zoom next to pan/tilt is Frigate's stale
                // template (OnvifConfig::relative_zoom), so the move goes on.
                Some(_) if !c.sh.cfg.relative_zoom && pt.is_some() => {
                    log::debug!("RelativeMove: Translation/Zoom ignored (relative_zoom off)");
                    None
                }
                Some(_) if !c.sh.cfg.relative_zoom => {
                    return Err(Fault::invalid_arg("relative zoom is off (relative_zoom in ptzd.conf)"));
                }
                Some(z) => {
                    zoom_ok(c, lens)?;
                    check_space(z, "TranslationGenericSpace")?;
                    Some(zoom_x(z, -1.0)?)
                }
                None => None,
            };
            if let Some(pt) = pt {
                // A missing space means the configured default, which is FOV.
                check_space(pt, "TranslationSpaceFov")?;
                let (x, y) = xy_unit(pt)?;
                let speed = speed_of(op)?;
                // Pan/tilt first: its offsets are in the frame at the current zoom.
                ptz.relative_move(lens, x, y, speed).map_err(map_err)?;
            }
            if let Some(dz) = dz.filter(|d| *d != 0.0) {
                ptz.zoom_relative(dz).map_err(map_err)?;
            }
            Ok("<tptz:RelativeMoveResponse/>".into())
        }
        "AbsoluteMove" => {
            let lens = lens_arg(op)?;
            let pos = op.child("Position");
            let pt = pos.and_then(|v| v.child("PanTilt"));
            let zoom = pos.and_then(|v| v.child("Zoom"));
            if pt.is_none() && zoom.is_none() {
                return Err(Fault::invalid_arg("Position/PanTilt or Position/Zoom missing"));
            }
            // Frigate zooms with a separate AbsoluteMove after pan/tilt is idle
            // (autotrack.py:818-835).
            let z = match zoom {
                Some(z) => {
                    zoom_ok(c, lens)?;
                    check_space(z, "PositionGenericSpace")?;
                    Some(zoom_x(z, 0.0)?)
                }
                None => None,
            };
            if let Some(pt) = pt {
                check_space(pt, "PositionGenericSpace")?;
                let (x, y) = xy_unit(pt)?;
                let speed = speed_of(op)?;
                ptz.absolute_move(x, y, speed).map_err(map_err)?;
            }
            if let Some(z) = z {
                ptz.zoom_absolute(z).map_err(map_err)?;
            }
            Ok("<tptz:AbsoluteMoveResponse/>".into())
        }
        other => Err(Fault::unsupported(other)),
    }
}

fn fin(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// If the request names a space it must be the supported one.
fn check_space(n: &Node, needle: &str) -> Result<(), Fault> {
    match n.attr("space") {
        Some(s) if !s.is_empty() && !s.contains(needle) => Err(Fault::sender(
            &["InvalidArgVal", "SpaceNotSupported"],
            format!("unsupported space {s:?}, expected *{needle}"),
        )),
        _ => Ok(()),
    }
}

/// Zoom is the tele stream's digital zoom: refused on wide.
fn zoom_ok(c: &Ctx, lens: Lens) -> Result<(), Fault> {
    if lens == Lens::Tele && c.sh.ptz.has_zoom() {
        Ok(())
    } else {
        Err(Fault::sender(
            &["InvalidArgVal", "NoEntity"],
            format!("no zoom on profile {:?} (digital zoom is on tele)", lens.token()),
        ))
    }
}

/// Zoom value: the x attribute, or element text as a lenient fallback.
fn zoom_x(n: &Node, lo: f32) -> Result<f32, Fault> {
    let raw = n.attr("x").unwrap_or(n.text_trim());
    if raw.is_empty() {
        return Err(Fault::invalid_arg("Zoom x missing"));
    }
    let v = parse_f32(raw)?;
    if !(lo..=1.0).contains(&v) {
        return Err(Fault::sender(&["InvalidArgVal", "InvalidPosition"], format!("zoom {v} outside {lo}..1")));
    }
    Ok(v)
}

/// x/y attributes, each finite and within -1..1 (the advertised ranges;
/// Frigate interpolates through them, onvif.py:644-657).
fn xy_unit(n: &Node) -> Result<(f32, f32), Fault> {
    let get = |k: &str| -> Result<f32, Fault> {
        let v = parse_f32(n.attr(k).ok_or_else(|| Fault::invalid_arg(format!("{k} missing")))?)?;
        if !(-1.0..=1.0).contains(&v) {
            return Err(Fault::sender(
                &["InvalidArgVal", "InvalidPosition"],
                format!("{k}={v} outside -1..1"),
            ));
        }
        Ok(v)
    };
    Ok((get("x")?, get("y")?))
}

/// Speed/PanTilt -> one 0..1 value (the larger axis magnitude). Frigate always
/// sends 1 (autotrack.py:570); a Zoom speed alone is ignored.
fn speed_of(op: &Node) -> Result<Option<f32>, Fault> {
    let pt = match op.child("Speed").and_then(|s| s.child("PanTilt")) {
        Some(p) => p,
        None => return Ok(None),
    };
    let x = parse_f32(pt.attr("x").unwrap_or("0"))?.abs();
    let y = parse_f32(pt.attr("y").unwrap_or(pt.attr("x").unwrap_or("0")))?.abs();
    let v = x.max(y);
    if v > 1.0 {
        return Err(Fault::invalid_arg(format!("speed {v} outside 0..1")));
    }
    Ok(Some(v))
}

/// tt:PTZSpaces in schema order, `zoom` filling the zoom slots.
fn spaces(zoom: bool, rel_zoom: bool) -> String {
    let rng = "<tt:XRange><tt:Min>-1</tt:Min><tt:Max>1</tt:Max></tt:XRange>\
<tt:YRange><tt:Min>-1</tt:Min><tt:Max>1</tt:Max></tt:YRange>";
    let x = |lo: i32| format!("<tt:XRange><tt:Min>{lo}</tt:Min><tt:Max>1</tt:Max></tt:XRange>");
    let z = |tag: &str, uri: &str, lo: i32| {
        if zoom {
            format!("<tt:{tag}><tt:URI>{uri}</tt:URI>{}</tt:{tag}>", x(lo))
        } else {
            String::new()
        }
    };
    format!(
        "<tt:AbsolutePanTiltPositionSpace><tt:URI>{SPACE_ABS}</tt:URI>{rng}</tt:AbsolutePanTiltPositionSpace>{}\
<tt:RelativePanTiltTranslationSpace><tt:URI>{SPACE_FOV}</tt:URI>{rng}</tt:RelativePanTiltTranslationSpace>{}\
<tt:ContinuousPanTiltVelocitySpace><tt:URI>{SPACE_VEL}</tt:URI>{rng}</tt:ContinuousPanTiltVelocitySpace>{}",
        z("AbsoluteZoomPositionSpace", SPACE_ZOOM_ABS, 0),
        if rel_zoom { z("RelativeZoomTranslationSpace", SPACE_ZOOM_REL, -1) } else { String::new() },
        z("ContinuousZoomVelocitySpace", SPACE_ZOOM_VEL, -1),
    )
}

/// tt:PTZSpaces. Ranges are finite as Frigate needs (plan §3,
/// onvif.py:644). Zoom spaces for the tele configuration, or when no token
/// is given (onvif.py:484-518 reads them by index).
fn config_options(c: &Ctx, token: Option<&str>) -> String {
    let zoom = c.sh.ptz.has_zoom()
        && token.is_none_or(|t| t.is_empty() || t == ptz_config_token(Lens::Tele));
    format!(
        "<tptz:GetConfigurationOptionsResponse><tptz:PTZConfigurationOptions><tt:Spaces>{}\
</tt:Spaces><tt:PTZTimeout><tt:Min>PT0S</tt:Min><tt:Max>PT{}S</tt:Max></tt:PTZTimeout>\
</tptz:PTZConfigurationOptions></tptz:GetConfigurationOptionsResponse>",
        spaces(zoom, c.sh.cfg.relative_zoom),
        c_timeout_secs(c)
    )
}

fn c_timeout_secs(c: &Ctx) -> u64 {
    c.sh.cfg.max_continuous_timeout.as_secs()
}

fn node_xml(c: &Ctx) -> String {
    format!(
        "<tptz:PTZNode token=\"{PTZ_NODE_TOKEN}\" FixedHomePosition=\"false\"><tt:Name>{PTZ_NODE_TOKEN}</tt:Name>\
<tt:SupportedPTZSpaces>{}</tt:SupportedPTZSpaces><tt:MaximumNumberOfPresets>{}</tt:MaximumNumberOfPresets>\
<tt:HomeSupported>false</tt:HomeSupported></tptz:PTZNode>",
        spaces(c.sh.ptz.has_zoom(), c.sh.cfg.relative_zoom),
        c.sh.cfg.max_presets
    )
}

