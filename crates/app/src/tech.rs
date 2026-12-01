//! The "Detalles técnicos" panel: what the engine is doing, in Spanish and aligned.
//!
//! Pure formatting over [`play_audio::AudioStats`]: the sheet reads the snapshot only while the
//! panel is visible (at ~2 Hz) and copies this same text to the clipboard.

use play_audio::AudioStats;

/// One row of the panel: label on the left, value on the right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TechRow {
    pub label: String,
    pub value: String,
}

/// "44,1 kHz", "96 kHz": the decimal comma of the reader.
pub fn khz_text(rate: u32) -> String {
    let text = format!("{:.1}", f64::from(rate) / 1000.0);
    text.strip_suffix(".0").map_or_else(|| text.replace(".", ","), str::to_string)
}

/// "3 s", "Apagado" for the crossfade the engine runs.
pub fn crossfade_text(crossfade: std::time::Duration) -> String {
    let secs = crossfade.as_secs();
    if secs == 0 {
        "Apagado".to_string()
    } else {
        format!("{secs} s")
    }
}

/// "1×", "1,5×": like the speed button.
pub fn speed_text(speed: f32) -> String {
    crate::playback::speed_label(speed)
}

/// The panel rows for `stats` (plus a few app-side switches the stats do not carry: whether the
/// equalizer shapes the sound is in the stats, but silence skipping lives in the prefs).
pub fn tech_rows(stats: &AudioStats, skip_enabled: bool, skip_text: &str) -> Vec<TechRow> {
    let row = |label: &str, value: String| TechRow { label: label.to_string(), value };
    let mut rows = Vec::new();
    rows.push(row(
        "Códec",
        stats.codec.clone().unwrap_or_else(|| "Desconocido".to_string()),
    ));
    rows.push(row(
        "Contenedor",
        stats.container.clone().unwrap_or_else(|| "Desconocido".to_string()),
    ));
    rows.push(row(
        "Origen",
        match (stats.source_rate, stats.source_bits, stats.source_channels) {
            (Some(rate), Some(bits), Some(ch)) => {
                format!("{} kHz · {} bits · {} can.", khz_text(rate), bits, ch)
            }
            (Some(rate), None, Some(ch)) => format!("{} kHz · {} can.", khz_text(rate), ch),
            (Some(rate), _, _) => format!("{} kHz", khz_text(rate)),
            _ => "Desconocido".to_string(),
        },
    ));
    rows.push(row(
        "Salida",
        match &stats.device_name {
            Some(name) => format!("{} kHz · {} can. · {name}", khz_text(stats.output_rate), stats.output_channels),
            None => format!("{} kHz · {} can.", khz_text(stats.output_rate), stats.output_channels),
        },
    ));
    rows.push(row(
        "Remuestreo",
        if stats.resampled { "Sí".to_string() } else { "No".to_string() },
    ));
    rows.push(row("Velocidad", speed_text(stats.speed)));
    rows.push(row("Crossfade", crossfade_text(stats.crossfade)));
    rows.push(row(
        "Ecualizador",
        if stats.eq_enabled { "Activo".to_string() } else { "Apagado".to_string() },
    ));
    rows.push(row(
        "Omitir silencios",
        if skip_enabled { format!("Activo ({skip_text})") } else { "Apagado".to_string() },
    ));
    rows.push(row(
        "Normalización",
        if stats.normalization_db.abs() < 0.05 {
            "Apagada".to_string()
        } else {
            format!("{:.1} dB", stats.normalization_db).replace(".", ",")
        },
    ));
    rows.push(row(
        "Limitador",
        if stats.limiter_engaged { "Actuó".to_string() } else { "Sin actuar".to_string() },
    ));
    rows.push(row(
        "Bitrate",
        match stats.bitrate_kbps {
            Some(kbps) => format!("{} kbps (estimado)", kbps.round() as u64),
            None => "Local o aún sin datos".to_string(),
        },
    ));
    rows.push(row("Búfer", format!("{} ms en cola", stats.queue_ms)));
    rows.push(row(
        "Adelanto",
        match stats.buffered_ahead_ms {
            Some(ms) => format!("{} ms", ms),
            None => "Local o desconocido".to_string(),
        },
    ));
    rows.push(row("Cortes", format!("{}", stats.underruns)));
    rows.push(row("Reintentos", format!("{}", stats.http_retries)));
    rows
}

/// The rows as plain text, one per line, for the "Copiar" button.
pub fn tech_text(rows: &[TechRow]) -> String {
    rows.iter()
        .map(|row| format!("{}: {}", row.label, row.value))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats() -> AudioStats {
        AudioStats {
            codec: Some("FLAC".to_string()),
            container: Some("flac".to_string()),
            source_rate: Some(96_000),
            source_bits: Some(24),
            source_channels: Some(2),
            output_rate: 48_000,
            output_channels: 2,
            resampled: true,
            device_name: Some("Altavoces".to_string()),
            speed: 1.25,
            crossfade: std::time::Duration::from_secs(4),
            eq_enabled: true,
            normalization_db: -3.0,
            limiter_engaged: true,
            bitrate_kbps: Some(845.6),
            queue_ms: 320,
            buffered_ahead_ms: Some(20_000),
            underruns: 2,
            http_retries: 1,
            output_latency_ms: None,
        }
    }

    #[test]
    fn the_panel_reads_in_spanish_and_marks_estimates() {
        let rows = tech_rows(&stats(), true, "−50 dB · 500 ms");
        let get = |label: &str| rows.iter().find(|row| row.label == label).unwrap().value.clone();
        assert_eq!(get("Códec"), "FLAC");
        assert_eq!(get("Origen"), "96 kHz · 24 bits · 2 can.");
        assert!(get("Salida").contains("Altavoces"));
        assert_eq!(get("Remuestreo"), "Sí");
        assert_eq!(get("Velocidad"), "1,25×");
        assert_eq!(get("Crossfade"), "4 s");
        assert_eq!(get("Ecualizador"), "Activo");
        assert!(get("Omitir silencios").starts_with("Activo"));
        assert!(get("Bitrate").contains("estimado"));
        assert_eq!(get("Cortes"), "2");
        assert_eq!(khz_text(44_100), "44,1");
        assert_eq!(khz_text(96_000), "96");
        assert_eq!(crossfade_text(std::time::Duration::ZERO), "Apagado");
    }

    #[test]
    fn missing_data_reads_as_unknown_not_as_blank() {
        let mut missing = stats();
        missing.codec = None;
        missing.bitrate_kbps = None;
        missing.buffered_ahead_ms = None;
        let rows = tech_rows(&missing, false, "");
        let get = |label: &str| rows.iter().find(|row| row.label == label).unwrap().value.clone();
        assert_eq!(get("Códec"), "Desconocido");
        assert_eq!(get("Bitrate"), "Local o aún sin datos");
        assert_eq!(get("Omitir silencios"), "Apagado");
        let text = tech_text(&rows);
        assert!(text.contains("Códec: Desconocido"));
    }
}
