// Tabela e jogos do Brasileirão (Série A) para o painel dos eventos marcados como
// Brasileirão. Os dados vêm da API pública da ESPN (sem chave) e ficam em cache aqui,
// então a sala inteira consultando não multiplica as chamadas lá fora.
import express from 'express';
import { logger } from './logger.js';
import { requireUser } from './auth.js';

export const LEAGUES = { 'bra.1': 'Brasileirão Série A' };

const ESPN = 'https://site.api.espn.com/apis/site/v2/sports/soccer';
const LIVE_TTL = 20_000; // jogo rolando (ou começando): placar quase em tempo real
const IDLE_TTL = 5 * 60_000;
const SOON = 20 * 60_000; // jogo começa em até 20 min: já atualiza no ritmo de "ao vivo"

const cache = new Map(); // liga -> { at, ttl, data, pending }

/** Ano da temporada no horário de Brasília. */
const seasonYear = () => Number(new Intl.DateTimeFormat('en', { timeZone: 'America/Sao_Paulo', year: 'numeric' }).format(new Date()));

async function fetchSeason(league, year) {
  const res = await fetch(`${ESPN}/${league}/scoreboard?dates=${year}&limit=500`, {
    headers: { Accept: 'application/json' },
    signal: AbortSignal.timeout(10_000),
  });
  if (!res.ok) throw new Error(`ESPN respondeu ${res.status}`);
  return res.json();
}

const num = (v) => {
  const n = Number(v);
  return Number.isFinite(n) ? n : null;
};

function normalize(raw, league, year) {
  const teams = new Map();
  const byId = new Map();
  for (const event of raw?.events || []) {
    const comp = event.competitions?.[0];
    const home = comp?.competitors?.find((c) => c.homeAway === 'home');
    const away = comp?.competitors?.find((c) => c.homeAway === 'away');
    if (!comp || !home?.team?.id || !away?.team?.id) continue;
    for (const c of [home, away]) {
      const t = c.team;
      if (!teams.has(t.id)) {
        teams.set(t.id, {
          id: String(t.id),
          name: String(t.shortDisplayName || t.displayName || t.name || t.abbreviation || '').slice(0, 40),
          abbr: String(t.abbreviation || '').slice(0, 6),
          logo: typeof t.logo === 'string' && t.logo.startsWith('https://') ? t.logo : '',
        });
      }
    }
    const type = comp.status?.type || {};
    const state = ['pre', 'in', 'post'].includes(type.state) ? type.state : 'pre';
    // Adiado/cancelado: conta como não jogado (o simulador deixa preencher)
    const void_ = /POSTPONED|CANCELED|CANCELLED|SUSPENDED|ABANDONED/.test(type.name || '');
    const match = {
      id: String(event.id),
      date: event.date || comp.date || null,
      home: String(home.team.id),
      away: String(away.team.id),
      hs: state === 'pre' || void_ ? null : num(home.score),
      as: state === 'pre' || void_ ? null : num(away.score),
      state: void_ ? 'pre' : state,
      clock: state !== 'in' ? ''
        : type.name === 'STATUS_HALFTIME' ? 'Intervalo'
          : String(type.shortDetail || comp.status?.displayClock || '').replace(/^HT$/, 'Intervalo').slice(0, 20),
      detail: void_ ? 'Adiado' : '',
    };
    byId.set(match.id, match);
  }
  // A ESPN às vezes repete um jogo remarcado: fica o que tem resultado
  const byPair = new Map();
  for (const m of byId.values()) {
    const key = `${m.home}-${m.away}`;
    const prev = byPair.get(key);
    const rank = { post: 3, in: 2, pre: 1 };
    if (!prev || rank[m.state] > rank[prev.state]) byPair.set(key, m);
  }
  const matches = [...byPair.values()].sort((a, b) => String(a.date).localeCompare(String(b.date)));
  return { league, name: LEAGUES[league], season: year, teams: [...teams.values()], matches, updatedAt: Date.now() };
}

function ttlFor(data) {
  const now = Date.now();
  const hot = data.matches.some((m) => m.state === 'in' || (m.state === 'pre' && m.date && Math.abs(Date.parse(m.date) - now) < SOON));
  return hot ? LIVE_TTL : IDLE_TTL;
}

export async function leagueData(league) {
  const entry = cache.get(league);
  if (entry?.data && Date.now() - entry.at < entry.ttl) return entry.data;
  if (entry?.pending) return entry.pending;
  const pending = (async () => {
    let year = seasonYear();
    let data = normalize(await fetchSeason(league, year), league, year);
    // Começo do ano, antes da primeira rodada: mostra a temporada passada
    if (!data.matches.some((m) => m.state !== 'pre')) {
      const previous = normalize(await fetchSeason(league, year - 1), league, year - 1);
      if (previous.matches.length) data = previous;
    }
    cache.set(league, { at: Date.now(), ttl: ttlFor(data), data, pending: null });
    return data;
  })();
  cache.set(league, { ...(entry || {}), pending });
  try {
    return await pending;
  } catch (err) {
    // Falhou: devolve o último que deu certo, se tiver, e tenta de novo em 30 s
    cache.set(league, { ...(entry || {}), at: Date.now(), ttl: 30_000, pending: null });
    if (entry?.data) return entry.data;
    throw err;
  }
}

export function footballRouter() {
  const router = express.Router();
  router.get('/api/football/:league', requireUser, async (req, res) => {
    const league = req.params.league;
    if (!LEAGUES[league]) return res.status(404).json({ error: 'Campeonato não suportado.' });
    try {
      res.set('Cache-Control', 'private, no-cache').json(await leagueData(league));
    } catch (err) {
      logger.warn(`[futebol] Falha ao buscar ${league}:`, err?.message || err);
      res.status(502).json({ error: 'Não deu pra carregar a tabela agora. Tenta de novo em instantes.' });
    }
  });
  return router;
}
