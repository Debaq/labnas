import { useCallback, useEffect, useMemo, useState } from 'react'
import { Loader2, Plus, Radio, Search, Star, X } from 'lucide-react'
import { errorMessage } from '../lib/errors'
import { useEvent } from '../events/useEvents'
import { useAuth } from '../auth/AuthContext'
import {
  searchRadios, fetchRadioCountries, fetchSavedRadios, playRadio, addFavoriteRadio,
  removeFavoriteRadio, addCustomRadio,
  type MusicState, type RadioStation, type RadioCountry, type SavedRadios,
} from '../api'

const COUNTRY_KEY = 'labnas-radio-country'
const WORLD = ''

// Generos de Radio Browser (las etiquetas vienen en ingles)
const GENRES: { label: string; tag: string }[] = [
  { label: 'Todas', tag: '' },
  { label: 'Noticias', tag: 'news' },
  { label: 'Rock', tag: 'rock' },
  { label: 'Pop', tag: 'pop' },
  { label: 'Clásica', tag: 'classical' },
  { label: 'Jazz', tag: 'jazz' },
  { label: 'Cumbia', tag: 'cumbia' },
  { label: 'Electrónica', tag: 'electronic' },
  { label: 'Folclor', tag: 'folk' },
  { label: 'Deportes', tag: 'sports' },
  { label: 'Retro', tag: '80s' },
]

const regionNames = (() => {
  try { return new Intl.DisplayNames(['es'], { type: 'region' }) } catch { return null }
})()
function countryName(code: string, fallback: string) {
  try { return regionNames?.of(code) || fallback } catch { return fallback }
}

function StationLogo({ src, size }: { src: string; size: number }) {
  const [broken, setBroken] = useState(false)
  if (!src || broken) {
    return (
      <div className="rounded flex items-center justify-center shrink-0"
        style={{ width: size, height: size, backgroundColor: 'var(--accent)' + '20', color: 'var(--accent)' }}>
        <Radio size={size * 0.5} />
      </div>
    )
  }
  return <img src={src} alt="" loading="lazy" referrerPolicy="no-referrer" onError={() => setBroken(true)}
    className="rounded object-contain shrink-0" style={{ width: size, height: size, backgroundColor: '#fff' }} />
}

function stationDetail(s: RadioStation) {
  const parts: string[] = []
  if (s.state) parts.push(s.state)
  else if (s.country) parts.push(s.country)
  const tags = s.tags.split(',').map(t => t.trim()).filter(Boolean).slice(0, 2)
  if (tags.length) parts.push(tags.join(', '))
  if (s.codec) parts.push(s.bitrate ? `${s.codec} ${s.bitrate}k` : s.codec)
  return parts.join(' · ')
}

export default function RadiosTab({ musicState, onState }: {
  musicState: MusicState
  onState: (ms: MusicState) => void
}) {
  const { canModule } = useAuth()
  const canPlay = canModule('music', 'usar')
  const canManage = canModule('music', 'gestionar')

  const [country, setCountry] = useState(() => localStorage.getItem(COUNTRY_KEY) ?? 'CL')
  const [countries, setCountries] = useState<RadioCountry[]>([])
  const [query, setQuery] = useState('')
  const [appliedQuery, setAppliedQuery] = useState('')
  const [tag, setTag] = useState('')
  // Resultados de la busqueda `key` (pais|texto|genero); mientras no calza, esta cargando
  const [page, setPage] = useState<{ key: string; list: RadioStation[]; offset: number; more: boolean }>(
    { key: '', list: [], offset: 0, more: false })
  const [loadingMore, setLoadingMore] = useState(false)
  const [busy, setBusy] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [saved, setSaved] = useState<SavedRadios>({ favorites: [], recent: [] })
  const [showCustom, setShowCustom] = useState(false)
  const [customName, setCustomName] = useState('')
  const [customUrl, setCustomUrl] = useState('')

  const showError = useCallback((e: unknown, fallback: string) => {
    setError(errorMessage(e) || fallback)
    setTimeout(() => setError(null), 6000)
  }, [])

  const loadSaved = useCallback(() => { fetchSavedRadios().then(setSaved).catch(() => {}) }, [])
  useEffect(() => { loadSaved() }, [loadSaved])
  useEvent('music.radios', loadSaved, loadSaved)

  useEffect(() => { fetchRadioCountries().then(setCountries).catch(() => {}) }, [])
  useEffect(() => { localStorage.setItem(COUNTRY_KEY, country) }, [country])

  // Buscar cada vez que cambia pais, genero o la busqueda aplicada
  const searchKey = `${country}|${appliedQuery}|${tag}`
  useEffect(() => {
    let cancelled = false
    searchRadios({ country, q: appliedQuery, tag })
      .then(list => { if (!cancelled) setPage({ key: searchKey, list, offset: 0, more: list.length >= 60 }) })
      .catch(e => {
        if (cancelled) return
        setPage({ key: searchKey, list: [], offset: 0, more: false })
        showError(e, 'Error buscando radios')
      })
    return () => { cancelled = true }
  }, [country, appliedQuery, tag, searchKey, showError])
  const loading = page.key !== searchKey
  const results = loading ? [] : page.list

  async function loadMore() {
    const next = page.offset + 60
    setLoadingMore(true)
    try {
      const list = await searchRadios({ country, q: appliedQuery, tag, offset: next })
      setPage(prev => {
        if (prev.key !== searchKey) return prev
        const seen = new Set(prev.list.map(s => s.uuid))
        return { key: prev.key, list: [...prev.list, ...list.filter(s => !seen.has(s.uuid))], offset: next, more: list.length >= 60 }
      })
    } catch (e) { showError(e, 'Error buscando radios') } finally { setLoadingMore(false) }
  }

  async function handlePlay(s: RadioStation, force: boolean) {
    setBusy(s.uuid)
    try { onState(await playRadio(s.uuid, force)); loadSaved() }
    catch (e) { showError(e, 'No se pudo poner la radio') }
    finally { setBusy(null) }
  }

  async function toggleFavorite(s: RadioStation) {
    try {
      if (s.favorite) await removeFavoriteRadio(s.uuid)
      else await addFavoriteRadio(s.uuid)
      setPage(prev => ({ ...prev, list: prev.list.map(r => r.uuid === s.uuid ? { ...r, favorite: !s.favorite } : r) }))
      loadSaved()
    } catch (e) { showError(e, 'No se pudo cambiar la favorita') }
  }

  async function handleCustom() {
    if (!customName.trim() || !customUrl.trim()) return
    setBusy('custom')
    try {
      await addCustomRadio(customName.trim(), customUrl.trim())
      setCustomName(''); setCustomUrl(''); setShowCustom(false)
      loadSaved()
    } catch (e) { showError(e, 'No se pudo agregar la radio') } finally { setBusy(null) }
  }

  const favUuids = useMemo(() => new Set(saved.favorites.map(s => s.uuid)), [saved.favorites])
  const playingUuid = musicState.current?.id.startsWith('radio:') ? musicState.current.id.slice(6) : null
  const countryLabel = country === WORLD ? 'el mundo' : countryName(country, country)

  function row(s: RadioStation) {
    const fav = s.favorite || favUuids.has(s.uuid)
    const playing = playingUuid === s.uuid
    return (
      <div key={s.uuid} className="flex items-center gap-2 px-2 py-1.5 rounded-lg group"
        style={{ backgroundColor: playing ? 'var(--accent)' + '18' : 'var(--bg-tertiary)', border: playing ? '1px solid var(--accent)' + '50' : '1px solid transparent' }}>
        <button className="shrink-0" disabled={!canPlay || busy !== null} onClick={() => handlePlay(s, true)} title="Escuchar ahora">
          <StationLogo src={s.favicon} size={28} />
        </button>
        <div className="flex-1 min-w-0 cursor-pointer" onClick={() => canPlay && busy === null && handlePlay(s, true)}>
          <p className="text-[11px] truncate leading-tight" style={{ color: 'var(--text-primary)' }}>
            {s.name}{s.custom && <span className="opacity-50"> · propia</span>}
          </p>
          <p className="text-[9px] truncate" style={{ color: 'var(--text-secondary)' }}>{stationDetail(s) || 'Radio en vivo'}</p>
        </div>
        {canPlay && (
          <button onClick={() => toggleFavorite({ ...s, favorite: fav })} className="p-0.5 shrink-0"
            title={fav ? `Quitar de favoritas${s.favorited_by ? ` (la puso ${s.favorited_by})` : ''}` : 'Agregar a favoritas del laboratorio'}
            style={{ color: fav ? 'var(--warning)' : 'var(--text-secondary)', opacity: fav ? 1 : 0.6 }}>
            <Star size={12} fill={fav ? 'currentColor' : 'none'} />
          </button>
        )}
        {canPlay && (busy === s.uuid ? (
          <Loader2 size={13} className="animate-spin shrink-0" style={{ color: 'var(--accent)' }} />
        ) : musicState.current && !playing ? (
          <button onClick={() => handlePlay(s, false)} className="p-0.5 shrink-0 opacity-0 group-hover:opacity-100"
            style={{ color: 'var(--accent)' }} title="Agregar a la cola">
            <Plus size={13} />
          </button>
        ) : null)}
      </div>
    )
  }

  return (
    <div className="px-3 py-2 space-y-2">
      {/* Pais + busqueda */}
      <div className="flex items-center gap-1">
        <select value={country} onChange={e => setCountry(e.target.value)}
          className="w-24 px-1 py-1 rounded-lg text-[10px] outline-none cursor-pointer"
          style={{ backgroundColor: 'var(--input-bg)', color: 'var(--text-primary)', border: '1px solid var(--input-border)' }}>
          <option value="CL">Chile</option>
          <option value={WORLD}>Todo el mundo</option>
          {countries.filter(c => c.code !== 'CL').map(c => (
            <option key={c.code} value={c.code}>{countryName(c.code, c.name)} ({c.stations})</option>
          ))}
        </select>
        <input value={query} onChange={e => setQuery(e.target.value)}
          onKeyDown={e => e.key === 'Enter' && setAppliedQuery(query.trim())}
          placeholder="Nombre de la radio..."
          className="flex-1 min-w-0 px-2 py-1 rounded-lg text-[10px] outline-none"
          style={{ backgroundColor: 'var(--input-bg)', color: 'var(--text-primary)', border: '1px solid var(--input-border)' }} />
        {appliedQuery ? (
          <button onClick={() => { setQuery(''); setAppliedQuery('') }} className="p-1 rounded-lg" style={{ color: 'var(--text-secondary)' }} title="Limpiar">
            <X size={12} />
          </button>
        ) : (
          <button onClick={() => setAppliedQuery(query.trim())} className="p-1 rounded-lg" style={{ backgroundColor: 'var(--accent)', color: '#fff' }}>
            <Search size={12} />
          </button>
        )}
      </div>

      {/* Generos */}
      <div className="flex flex-wrap gap-1">
        {GENRES.map(g => (
          <button key={g.label} onClick={() => setTag(g.tag)}
            className="px-1.5 py-0.5 rounded-full text-[9px] font-medium"
            style={{
              backgroundColor: tag === g.tag ? 'var(--accent)' : 'var(--bg-tertiary)',
              color: tag === g.tag ? '#fff' : 'var(--text-secondary)',
            }}>
            {g.label}
          </button>
        ))}
      </div>

      {error && (
        <div className="px-2 py-1.5 rounded-lg text-[10px]" style={{ backgroundColor: 'var(--danger)' + '15', color: 'var(--danger)' }}>{error}</div>
      )}

      {/* Favoritas del laboratorio */}
      {saved.favorites.length > 0 && (
        <div>
          <p className="text-[10px] font-medium mb-1 flex items-center gap-1" style={{ color: 'var(--text-secondary)' }}>
            <Star size={10} /> Favoritas del laboratorio
          </p>
          <div className="space-y-1">{saved.favorites.map(row)}</div>
        </div>
      )}

      {saved.recent.length > 0 && !appliedQuery && (
        <div>
          <p className="text-[10px] font-medium mb-1" style={{ color: 'var(--text-secondary)' }}>Escuchadas hace poco</p>
          <div className="space-y-1">{saved.recent.slice(0, 4).map(row)}</div>
        </div>
      )}

      {canManage && (
        showCustom ? (
          <div className="p-2 rounded-lg space-y-1" style={{ backgroundColor: 'var(--bg-tertiary)', border: '1px solid var(--border)' }}>
            <input value={customName} onChange={e => setCustomName(e.target.value)} placeholder="Nombre"
              className="w-full px-2 py-1 rounded text-[10px] outline-none"
              style={{ backgroundColor: 'var(--input-bg)', color: 'var(--text-primary)', border: '1px solid var(--input-border)' }} />
            <input value={customUrl} onChange={e => setCustomUrl(e.target.value)} placeholder="https://… (URL del stream)"
              className="w-full px-2 py-1 rounded text-[10px] outline-none"
              style={{ backgroundColor: 'var(--input-bg)', color: 'var(--text-primary)', border: '1px solid var(--input-border)' }} />
            <div className="flex gap-1">
              <button onClick={handleCustom} disabled={busy === 'custom' || !customName.trim() || !customUrl.trim()}
                className="flex-1 py-1 rounded text-[10px] font-medium" style={{ backgroundColor: 'var(--accent)', color: '#fff' }}>
                {busy === 'custom' ? 'Revisando…' : 'Agregar a favoritas'}
              </button>
              <button onClick={() => setShowCustom(false)} className="px-2 py-1 rounded text-[10px]" style={{ color: 'var(--text-secondary)' }}>Cancelar</button>
            </div>
          </div>
        ) : (
          <button onClick={() => setShowCustom(true)} className="text-[9px] hover:underline" style={{ color: 'var(--accent)' }}>
            + Radio que no aparece (por URL)
          </button>
        )
      )}

      {/* Resultados del directorio */}
      <div>
        <p className="text-[10px] font-medium mb-1" style={{ color: 'var(--text-secondary)' }}>
          {appliedQuery ? `«${appliedQuery}» en ${countryLabel}` : `Más escuchadas en ${countryLabel}`}
        </p>
        {loading ? (
          <div className="flex justify-center py-4"><Loader2 size={16} className="animate-spin" style={{ color: 'var(--accent)' }} /></div>
        ) : results.length === 0 ? (
          <p className="text-center py-3 text-[10px]" style={{ color: 'var(--text-secondary)' }}>Sin radios con ese filtro</p>
        ) : (
          <div className="space-y-1">
            {results.map(row)}
            {page.more && (
              <button onClick={loadMore} disabled={loadingMore} className="w-full py-1 rounded-lg text-[10px]"
                style={{ color: 'var(--accent)', border: '1px solid var(--accent)' + '40' }}>
                {loadingMore ? 'Cargando…' : 'Ver más'}
              </button>
            )}
          </div>
        )}
      </div>

      <p className="text-[8px] text-center pt-1" style={{ color: 'var(--text-secondary)', opacity: 0.6 }}>
        Directorio: radio-browser.info · suenan en el parlante del NAS
      </p>
    </div>
  )
}
