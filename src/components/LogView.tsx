import { useEffect, useState } from "react";
import * as ipc from "../lib/ipc";
import type { CallRow, FreqRow, RecordingRow } from "../lib/ipc";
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
  { id: "FM", label: "FM" },
  { id: "AM", label: "AM" },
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

type View = "calls" | "audio" | "freqs";

/** Recordings to play one after the other. */
interface Playing {
  ids: number[];
  title: string;
}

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
  const [recs, setRecs] = useState<RecordingRow[]>([]);
  const [playing, setPlaying] = useState<Playing | null>(null);
  const [view, setView] = usePersistent<View>("logView", "calls");
  const byFreq = view === "freqs";
  const [note, setNote] = useState("");
  const [group, setGroup] = usePersistent("logGroup", true);

  const filter = (): ipc.LogFilter => ({ fromMs: fromMs(range), protocol, text, limit: 2000, group });

  useEffect(() => {
    let alive = true;
    const load = () =>
      (byFreq
        ? ipc.freqSummary(filter()).then((r) => alive && setFreqs(r))
        : view === "audio"
          ? ipc.recordingsQuery(filter()).then((r) => alive && setRecs(r))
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
  }, [text, protocol, range, group, view]);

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
          <button className={view === "calls" ? "pchip on" : "pchip"} onClick={() => setView("calls")}>
            Çağrılar
          </button>
          <button
            className={view === "audio" ? "pchip on" : "pchip"}
            onClick={() => setView("audio")}
            title="Kaydedilen bütün konuşmalar, FM ve AM dahil"
          >
            Ses kayıtları
          </button>
          <button
            className={byFreq ? "pchip on" : "pchip"}
            onClick={() => setView("freqs")}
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
        {view === "calls" && (
          <label className="log-group" title="Aynı frekans, kişi ve erişim kodundaki art arda konuşmaları tek satırda topla">
            <input type="checkbox" checked={group} onChange={(e) => setGroup(e.target.checked)} />
            Birleştir
          </label>
        )}
        <span className="muted">{byFreq ? `${freqs.length} frekans` : `${view === "audio" ? recs.length : rows.length} satır`}</span>
        <span style={{ flex: 1 }} />
        {view !== "audio" && (
          <button className="btn" onClick={exportCsv} title="Filtrelenmiş kayıtları Excel'de açılabilir dosyaya yaz">
            CSV'ye aktar
          </button>
        )}
        <button className="btn" onClick={() => (view === "audio" ? ipc.openVoiceDir() : ipc.openLogDir()).catch((e) => setNote(String(e)))}>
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
      ) : view === "audio" ? (
        <RecordingTable rows={recs} playing={playing} onPlay={setPlaying} onTune={onTune} />
      ) : (
      <div className="log-table-wrap">
        <table className="log-table">
          <thead>
            <tr>
              <th></th>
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
                <td>
                  {r.audio.length > 0 && (
                    <PlayButton
                      ids={r.audio}
                      title={`${formatMHz(r.freqHz, 5)} · ${protoName(r.protocol)} · TG ${r.talkgroup || "?"} · ${when(r.lastMs)}`}
                      playing={playing}
                      onPlay={setPlaying}
                    />
                  )}
                </td>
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
      {playing && <Player key={playing.ids.join()} item={playing} onClose={() => setPlaying(null)} />}
    </div>
  );
}

function PlayButton(p: Playing & { playing: Playing | null; onPlay: (x: Playing | null) => void }) {
  const on = p.playing?.ids.join() === p.ids.join();
  return (
    <button
      className={on ? "icon play on" : "icon play"}
      onClick={(e) => {
        e.stopPropagation(); // the row itself tunes to the frequency
        p.onPlay(on ? null : { ids: p.ids, title: p.title });
      }}
      title={on ? "Durdur" : p.ids.length > 1 ? `Dinle (${p.ids.length} konuşma, sırayla)` : "Dinle"}
    >
      {on ? "■" : "▶"}
    </button>
  );
}

/** Plays the recordings of one row back to back. */
function Player({ item, onClose }: { item: Playing; onClose: () => void }) {
  const [i, setI] = useState(0);
  const [url, setUrl] = useState<string | null>(null);
  const [error, setError] = useState("");
  const id = item.ids[i];
  useEffect(() => {
    let alive = true;
    let made: string | null = null;
    ipc
      .recordingAudio(id)
      .then((buf) => {
        if (!alive) return;
        made = URL.createObjectURL(new Blob([buf], { type: "audio/wav" }));
        setError("");
        setUrl(made);
      })
      .catch((e) => alive && setError(String(e)));
    return () => {
      alive = false;
      if (made) URL.revokeObjectURL(made);
    };
  }, [id]);
  return (
    <div className="player">
      <span className="mono">{item.title}</span>
      {item.ids.length > 1 && <span className="muted">{i + 1} / {item.ids.length}</span>}
      {error ? (
        <span className="enc">{error}</span>
      ) : (
        <audio
          src={url ?? undefined}
          controls
          autoPlay
          onEnded={() => i + 1 < item.ids.length && setI(i + 1)}
        />
      )}
      <button className="icon" onClick={onClose} title="Kapat">✕</button>
    </div>
  );
}

/** Every recorded transmission, analog included. */
function RecordingTable(p: {
  rows: RecordingRow[];
  playing: Playing | null;
  onPlay: (x: Playing | null) => void;
  onTune: (hz: number) => void;
}) {
  return (
    <div className="log-table-wrap">
      <table className="log-table">
        <thead>
          <tr>
            <th></th>
            <th>Zaman</th>
            <th>Frekans</th>
            <th>Tür</th>
            <th>TG</th>
            <th>ID</th>
            <th>Süre</th>
          </tr>
        </thead>
        <tbody>
          {p.rows.map((r) => (
            <tr key={r.id} onClick={() => p.onTune(r.freqHz)} title="Bu frekansa git">
              <td>
                <PlayButton
                  ids={[r.id]}
                  title={`${formatMHz(r.freqHz, 5)} · ${protoName(r.protocol)} · ${when(r.startMs)}`}
                  playing={p.playing}
                  onPlay={p.onPlay}
                />
              </td>
              <td className="mono">{when(r.startMs)}</td>
              <td className="mono">{formatMHz(r.freqHz, 5)}</td>
              <td className="proto">{protoName(r.protocol)}</td>
              <td>{r.talkgroup}</td>
              <td>{r.source}</td>
              <td className="mono">{dur(r.durationMs)}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {p.rows.length === 0 && (
        <p className="hint log-empty">Bu filtreyle ses kaydı yok. Kayıt, Ayarlar → Kayıtlar'dan açılıp kapanır.</p>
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
