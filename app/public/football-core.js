// Leitura dos jogos da ESPN, usada pelo servidor (src/football.js) e pelo navegador.
// O navegador só busca direto na ESPN se o servidor não conseguir (a ESPN pode
// bloquear o IP da VPS; ela libera chamadas de qualquer site, CORS "*").

export const LEAGUES = { 'bra.1': 'Brasileirão Série A' };

const ESPN = 'https://site.api.espn.com/apis/site/v2/sports/soccer';

export const seasonUrl = (league, year) => `${ESPN}/${league}/scoreboard?dates=${year}&limit=500`;

/** Ano da temporada no horário de Brasília. */
export const seasonYear = () =>
  Number(new Intl.DateTimeFormat('en', { timeZone: 'America/Sao_Paulo', year: 'numeric' }).format(new Date()));

const hex = (v) => (typeof v === 'string' && /^[0-9a-f]{6}$/i.test(v) ? `#${v}` : '');

/** Gols do jogo, em ordem. Em gol contra, "team" já é o time que ganhou o gol. */
function goalsOf(comp) {
  return (comp.details || [])
    .filter((d) => d.scoringPlay && d.team?.id)
    .map((d) => ({
      team: String(d.team.id),
      clock: String(d.clock?.displayValue || '').slice(0, 10),
      who: String(d.athletesInvolved?.[0]?.displayName || d.athletesInvolved?.[0]?.shortName || '').slice(0, 60),
      og: d.ownGoal === true,
      pen: d.penaltyKick === true,
    }));
}

const num = (v) => {
  const n = Number(v);
  return Number.isFinite(n) ? n : null;
};

/** Resposta da ESPN -> { league, name, season, teams, matches, updatedAt }. */
export function normalizeSeason(raw, league, year) {
  const teams = new Map();
  const byId = new Map();
  for (const event of raw?.events || []) {
    const comp = event.competitions?.[0];
    const home = comp?.competitors?.find((c) => c.homeAway === 'home');
    const away = comp?.competitors?.find((c) => c.homeAway === 'away');
    if (!comp || !home?.team?.id || !away?.team?.id) continue;
    for (const c of [home, away]) {
      const t = c.team;
      if (!teams.has(String(t.id))) {
        teams.set(String(t.id), {
          id: String(t.id),
          name: String(t.shortDisplayName || t.displayName || t.name || t.abbreviation || '').slice(0, 40),
          abbr: String(t.abbreviation || '').slice(0, 6),
          logo: typeof t.logo === 'string' && t.logo.startsWith('https://') ? t.logo : '',
          color: hex(t.color),
          alt: hex(t.alternateColor),
        });
      }
    }
    const type = comp.status?.type || {};
    const state = ['pre', 'in', 'post'].includes(type.state) ? type.state : 'pre';
    // Adiado/cancelado: conta como não jogado (o simulador deixa preencher)
    const isVoid = /POSTPONED|CANCELED|CANCELLED|SUSPENDED|ABANDONED/.test(type.name || '');
    const match = {
      id: String(event.id),
      date: event.date || comp.date || null,
      home: String(home.team.id),
      away: String(away.team.id),
      hs: state === 'pre' || isVoid ? null : num(home.score),
      as: state === 'pre' || isVoid ? null : num(away.score),
      state: isVoid ? 'pre' : state,
      clock: state !== 'in' ? ''
        : type.name === 'STATUS_HALFTIME' ? 'Intervalo'
          : String(type.shortDetail || comp.status?.displayClock || '').replace(/^HT$/, 'Intervalo').slice(0, 20),
      detail: isVoid ? 'Adiado' : '',
    };
    // Gols (quem fez, minuto) só dos jogos rolando ou recém-acabados: é o que o anúncio usa
    const recent = state === 'in' || (state === 'post' && Date.now() - Date.parse(match.date || 0) < 4 * 3600_000);
    if (recent && !isVoid) match.goals = goalsOf(comp);
    byId.set(match.id, match);
  }
  // A ESPN às vezes repete um jogo remarcado: fica o que tem resultado
  const rank = { post: 3, in: 2, pre: 1 };
  const byPair = new Map();
  for (const m of byId.values()) {
    const key = `${m.home}-${m.away}`;
    const prev = byPair.get(key);
    if (!prev || rank[m.state] > rank[prev.state]) byPair.set(key, m);
  }
  const matches = [...byPair.values()].sort((a, b) => String(a.date).localeCompare(String(b.date)));
  return { league, name: LEAGUES[league], season: year, teams: [...teams.values()], matches, updatedAt: Date.now() };
}

/** Busca a temporada atual (ou a passada, antes da 1ª rodada do ano). */
export async function fetchLeague(league, fetchJson) {
  const year = seasonYear();
  const data = normalizeSeason(await fetchJson(seasonUrl(league, year)), league, year);
  if (data.matches.some((m) => m.state !== 'pre')) return data;
  const previous = normalizeSeason(await fetchJson(seasonUrl(league, year - 1)), league, year - 1);
  return previous.matches.length ? previous : data;
}
