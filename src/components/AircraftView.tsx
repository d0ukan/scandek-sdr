import { useEffect, useState } from "react";
import { sky, subscribeSky } from "../lib/aircraft";
import type { Aircraft } from "../lib/ipc";
import { AircraftMap } from "./AircraftMap";

interface Props {
  /** Receiving on 1090 MHz right now. */
  listening: boolean;
  /** A receiver is there to listen with. */
  canListen: boolean;
  onListen: () => void;
  onBack: () => void;
  onClose: () => void;
}

const nr = (v: number | null, unit: string) =>
  v === null ? "–" : `${Math.round(v).toLocaleString("tr-TR")} ${unit}`;

/** Squawk codes with a fixed meaning. */
const EMERGENCY: Record<string, string> = { "7500": "kaçırma", "7600": "telsiz arızası", "7700": "acil durum" };

const climb = (a: Aircraft) => (a.climbFpm === null || Math.abs(a.climbFpm) < 200 ? "" : a.climbFpm > 0 ? " ↑" : " ↓");

/** Aircraft in range: map and list. */
export function AircraftView({ listening, canListen, onListen, onBack, onClose }: Props) {
  const [, tick] = useState(0);
  const [selected, setSelected] = useState<string | null>(null);
  useEffect(() => subscribeSky(() => tick((n) => n + 1)), []);

  const list = [...sky.aircraft].sort((a, b) => (a.callsign || "~" + a.icao).localeCompare(b.callsign || "~" + b.icao));
  const placed = list.filter((a) => a.lat !== null).length;

  return (
    <div className="logview">
      <div className="log-bar">
        <span className="log-title">Uçaklar</span>
        {listening ? (
          <>
            <button className="btn" onClick={onBack} title="Uçakları bırakır, önceki frekansa döner">
              ■ Telsize dön
            </button>
            <span className="muted">
              {list.length} uçak · {placed} haritada · saniyede {sky.messages} mesaj
            </span>
          </>
        ) : (
          <button className="btn start" onClick={onListen} disabled={!canListen} title="1090 MHz'e geçer; bu sırada telsiz dinlenemez">
            ▶ Uçakları dinle
          </button>
        )}
        <span style={{ flex: 1 }} />
        <button className="icon log-close" onClick={onClose} title="Kapat (Esc)">✕</button>
      </div>
      <div className="air-body">
        <AircraftMap selected={selected} onSelect={setSelected} />
        <div className="air-list">
          {list.map((a) => (
            <button
              key={a.icao}
              className={a.icao === selected ? "air-row on" : "air-row"}
              onClick={() => setSelected(a.icao === selected ? null : a.icao)}
            >
              <span>
                <b>{a.callsign || a.icao}</b>
                <em>{a.onGround ? "yerde" : nr(a.altitudeFt, "ft") + climb(a)}</em>
              </span>
              <small>
                <i>{nr(a.speedKt === null ? null : a.speedKt * 1.852, "km/sa")}</i>
                <i>{a.lat === null ? "konum yok" : a.track === null ? "" : `${Math.round(a.track)}°`}</i>
              </small>
              {EMERGENCY[a.squawk] && <small className="air-alert">⚠ {a.squawk} {EMERGENCY[a.squawk]}</small>}
              {a.icao === selected && (
                <small>
                  <i>ICAO {a.icao}</i>
                  <i>{a.squawk && `Squawk ${a.squawk}`}</i>
                  <i>{Math.round(a.ageS)} sn önce</i>
                </small>
              )}
            </button>
          ))}
          {list.length === 0 && (
            <p className="hint">
              {listening
                ? "Uçak bekleniyor. Anten pencerede ya da dışarıda, dik ve 7 cm boyundayken en iyi alır."
                : "Uçakların yayınladığı konum, yükseklik ve hız burada görünür. Başlamak için ▶ Uçakları dinle'ye bas."}
            </p>
          )}
        </div>
      </div>
    </div>
  );
}
