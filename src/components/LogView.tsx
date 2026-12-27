import { useEffect, useState } from "react";
import * as ipc from "../lib/ipc";
import type { CallRow, FreqRow } from "../lib/ipc";
import { formatMHz } from "../lib/format";
import { usePersistent } from "../lib/persist";
import { protoName } from "./SidePanel";

const RANGES = [
  { id: "today", label: "Bugün" },
  { id: "24h", label: "Son 24 saat" },
  { id: "7d", label: "Son 7 gün" },
  { id: "all", label: "Tümü" },
] as const;
type RangeId = (typeof RANGES)[number]["id"];

const PROTOS = [
  { id: "", label: "Tüm protokoller" },
  { id: "DMR", label: "DMR" },
  { id: "P25", label: "P25" },
  { id: "NXDN", label: "NXDN" },
  { id: "DSTAR", label: "D-Star" },
  { id: "YSF", label: "YSF" },
  { id: "dPMR", label: "dPMR" },
  { id: "M17", label: "M17" },
];

function fromMs(r: RangeId): number {
  const now = Date.now();
  if (r === "today") {
    const d = new Date();
    d.setHours(0, 0, 0, 0);
    return d.getTime();
  }
  if (r === "24h") return now - 24 * 3600e3;
  if (r === "7d") return now - 7 * 24 * 3600e3;
  return 0;
}

const dur = (ms: number) => {
  const s = Math.round(ms / 1000);
  if (s >= 3600) return `${Math.floor(s / 3600)} sa ${Math.floor((s % 3600) / 60)} dk`;
  return s < 60 ? `${s} sn` : `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
};

const when = (ms: number) => {
  const d = new Date(ms);
  const today = new Date().toDateString() === d.toDateString();
  const time = d.toLocaleTimeString("tr-TR");
  return today ? time : `${d.toLocaleDateString("tr-TR")} ${time}`;
};

interface Props {
  onClose: () => void;
  onTune: (hz: number) => void;
}

/** Persistent log: single calls, or totals per frequency (what an overnight scan found). */
export function LogView({ onClose, onTune }: Props) {
  const [text, setText] = useState("");
  const [protocol, setProtocol] = useState("");
  const [range, setRange] = useState<RangeId>("24h");
  const [rows, setRows] = useState<CallRow[]>([]);
  const [freqs, setFreqs] = useState<FreqRow[]>([]);
  const [byFreq, setByFreq] = usePersistent("logByFreq", false);
  const [note, setNote] = useState("");
  const [group, setGroup] = usePersistent("logGroup", true);

  const filter = (): ipc.LogFilter => ({ fromMs: fromMs(range), protocol, text, limit: 2000, group });

  useEffect(() => {
    let alive = true;
    const load = () =>
      (byFreq
        ? ipc.freqSummary(filter()).then((r) => alive && setFreqs(r))
        : ipc.logQuery(filter()).then((r) => alive && setRows(r))
      )
        .catch((e) => alive && setNote(String(e)));
    load();
    const t = setInterval(load, 2000);
    return () => {
      alive = false;
      clearInterval(t);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [text, protocol, range, group, byFreq]);

  const exportCsv = async () => {
    try {
      const path = await ipc.logExport({ ...filter(), limit: 10000 }, byFreq);
      setNote(`CSV kaydedildi: ${path}`);
    } catch (e) {
      setNote(String(e));
    }
  };

  return (
    <div className="logview">
      <div className="log-bar">
        <div className="log-tabs">
          <button className={byFreq ? "pchip" : "pchip on"} onClick={() => setByFreq(false)}>
            Çağrılar
          </button>
          <button
            className={byFreq ? "pchip on" : "pchip"}
            onClick={() => setByFreq(true)}
            title="Tarama boyunca hangi frekansta kaç defa yayın bulundu"
          >
            Frekans özeti
          </button>
        </div>
        <input
          className="log-search"
          placeholder={byFreq ? "Ara: frekans" : "Ara: TG, ID veya frekans"}
          value={text}
          onChange={(e) => setText(e.target.value)}
          autoFocus
        />
        {!byFreq && (
          <select value={protocol} onChange={(e) => setProtocol(e.target.value)}>
            {PROTOS.map((p) => (
              <option key={p.id} value={p.id}>{p.label}</option>
            ))}
          </select>
        )}
        <select value={range} onChange={(e) => setRange(e.target.value as RangeId)}>
          {RANGES.map((r) => (
            <option key={r.id} value={r.id}>{r.label}</option>
          ))}
        </select>
        {!byFreq && (
          <label className="log-group" title="Aynı frekans, kişi ve erişim kodundaki art arda konuşmaları tek satırda topla">
            <input type="checkbox" checked={group} onChange={(e) => setGroup(e.target.checked)} />
            Birleştir
          </label>
        )}
        <span className="muted">{byFreq ? `${freqs.length} frekans` : `${rows.length} satır`}</span>
        <span style={{ flex: 1 }} />
        <button className="btn" onClick={exportCsv} title="Filtrelenmiş kayıtları Excel'de açılabilir dosyaya yaz">
          CSV'ye aktar
        </button>
        <button className="btn" onClick={() => ipc.openLogDir().catch((e) => setNote(String(e)))}>
          Klasörü aç
        </button>
        <button className="icon log-close" onClick={onClose} title="Kapat (Esc)">✕</button>
      </div>
      {note && (
        <div className="log-note" onClick={() => setNote("")}>
          {note}
        </div>
      )}
      {byFreq ? (
        <FreqTable rows={freqs} onTune={onTune} />
      ) : (
      <div className="log-table-wrap">
        <table className="log-table">
          <thead>
            <tr>
              <th>Zaman</th>
              <th>Adet</th>
              <th>Frekans</th>
              <th>Protokol</th>
              <th>TG</th>
              <th>ID</th>
              <th>Erişim</th>
              <th>Slot</th>
              <th>Süre</th>
              <th>BER</th>
              <th></th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => (
              <tr key={r.id} className={r.active ? "live" : undefined} onClick={() => onTune(r.freqHz)} title="Bu frekansa git">
                <td className="mono" title={r.count > 1 ? `İlk: ${when(r.startMs)}` : undefined}>
                  {when(r.lastMs)}
                </td>
                <td className="muted">{r.count > 1 ? `${r.count}×` : ""}</td>
                <td className="mono">{formatMHz(r.freqHz, 5)}</td>
                <td className="proto">{protoName(r.protocol)}</td>
                <td>{r.talkgroup}</td>
                <td>{r.source}</td>
                <td className="muted">{r.access}</td>
                <td className="muted">{r.slot || ""}</td>
                <td className="mono">{r.active ? "● canlı" : dur(r.durationMs)}</td>
                <td className="mono">{r.berPct === null ? "" : `${r.berPct.toFixed(1)}%`}</td>
                <td>
                  {r.encrypted && <span className="enc" title="Şifreli">🔒</span>}
                  {r.emergency && <span className="enc" title="Acil durum"> ⚠</span>}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
        {rows.length === 0 && <p className="hint log-empty">Bu filtreyle kayıt yok. Dijital modda çözülen her çağrı burada saklanır.</p>}
      </div>
      )}
    </div>
  );
}

/** Totals per frequency, most active first. */
function FreqTable({ rows, onTune }: { rows: FreqRow[]; onTune: (hz: number) => void }) {
  return (
    <div className="log-table-wrap">
      <table className="log-table">
        <thead>
          <tr>
            <th>Frekans</th>
            <th title="Taramanın bu frekansta kaç ayrı yayın bulduğu">Kaç defa</th>
            <th title="Çözülen dijital çağrı sayısı">Çağrı</th>
            <th>Tür</th>
            <th>TG</th>
            <th title="Tarayıcının dinlediği süre; yayının tamamı daha uzun olabilir">Dinlenen süre</th>
            <th>İlk</th>
            <th>Son</th>
            <th>En güçlü</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.freqHz} onClick={() => onTune(r.freqHz)} title="Bu frekansa git">
              <td className="mono">{formatMHz(r.freqHz, 5)}</td>
              <td className="mono">{r.count || ""}</td>
              <td className="mono">{r.calls || ""}</td>
              <td className={r.protocols ? "proto" : "muted"}>
                {r.protocols || r.label || "tanınmadı"}
                {r.encrypted && <span className="enc" title="Şifreli çağrı görüldü"> 🔒</span>}
              </td>
              <td>{r.talkgroups}</td>
              <td className="mono">{r.onAirMs >= 500 ? dur(r.onAirMs) : ""}</td>
              <td className="mono">{when(r.firstMs)}</td>
              <td className="mono">{when(r.lastMs)}</td>
              <td className="mono">{r.maxDb === null ? "" : `+${r.maxDb.toFixed(0)} dB`}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {rows.length === 0 && <p className="hint log-empty">Bu aralıkta kayıt yok. Tarama çalışırken bulunan her yayın burada toplanır.</p>}
    </div>
  );
}
