import type { SessionEvent, TaskMessage } from '$lib/api';
import { serverTimestampMs } from '$lib/serverTime';

const MAX_FRAGMENT_GAP_MS = 2_000;

function isCodexAgentMessage(event: SessionEvent): boolean {
	return event.source_type === 'acp'
		&& event.source_id === 'codex'
		&& event.event_type === 'runner_progress'
		&& event.payload?.item_type === 'agent_message';
}

function isSameAgentMessageStream(previous: SessionEvent, next: SessionEvent): boolean {
	if (!previous.attempt_id || previous.attempt_id !== next.attempt_id) return false;
	if (previous.session_id !== next.session_id) return false;
	if (previous.source_type !== next.source_type || previous.source_id !== next.source_id) return false;

	const previousMessageId = previous.payload?.message_id;
	const nextMessageId = next.payload?.message_id;
	return typeof previousMessageId === 'string'
		&& previousMessageId.length > 0
		&& typeof nextMessageId === 'string'
		&& nextMessageId.length > 0
		&& previousMessageId !== nextMessageId;
}

function isClearContinuation(previous: string, next: string): boolean {
	const previousText = previous.trimEnd();
	const nextText = next.trimStart();
	if (!previousText || !nextText) return false;

	const previousEndsWord = /[\p{L}\p{N}]$/u.test(previousText);
	const previousEndsLetter = /\p{L}$/u.test(previousText);
	const previousEndsJoinableToken = /[\p{L}\p{N}\p{M}'\u2019"\u201d)}\]]$/u.test(previousText);
	const previousEndsContinuation = /[,;:([{\-/\u2010-\u2014]$/u.test(previousText);
	const nextStartsLowercase = /^\p{Ll}/u.test(nextText);
	const nextIsClosingPunctuation = /^[,.;:!?%)}\]]$/u.test(nextText);
	const nextStartsCompoundSuffix = /^(?:-(?!-)|[\u2010-\u2014])\p{Ll}{2,}/u.test(nextText);

	return (previousEndsJoinableToken && nextIsClosingPunctuation)
		|| (previousEndsLetter && nextStartsCompoundSuffix)
		|| ((previousEndsWord || previousEndsContinuation) && nextStartsLowercase);
}

interface MessageBoundaryPoint {
	time: number;
	rank: number;
}

function buildMessageBoundaryPoints(messages: TaskMessage[]): MessageBoundaryPoint[] {
	const points: MessageBoundaryPoint[] = [];
	for (const message of messages) {
		const time = serverTimestampMs(message.timestamp);
		if (time === null) continue;
		points.push({ time, rank: message.role === 'user' ? 0 : 2 });
	}
	points.sort((left, right) => left.time - right.time || left.rank - right.rank);
	return points;
}

function hasMessageBoundary(
	previousTime: number | null,
	nextTime: number | null,
	points: MessageBoundaryPoint[],
): boolean {
	if (previousTime === null || nextTime === null) return true;
	if (points.length === 0) return false;

	// Binary search for the first message strictly after (previousTime, rank=1).
	let lo = 0;
	let hi = points.length;
	while (lo < hi) {
		const mid = (lo + hi) >>> 1;
		const point = points[mid];
		if (point.time > previousTime || (point.time === previousTime && point.rank > 1)) {
			hi = mid;
		} else {
			lo = mid + 1;
		}
	}
	if (lo >= points.length) return false;
	const candidate = points[lo];
	return candidate.time < nextTime || (candidate.time === nextTime && candidate.rank < 1);
}

function joinFragments(previous: string, next: string): string {
	const previousText = previous.trimEnd();
	const nextText = next.trimStart();
	const previousEndsAttachedDelimiter = /\S[\/\-\u2010-\u2014]$/u.test(previousText);
	const joinsWithoutSpace = /^[,.;:!?%)}\]]/u.test(nextText)
		|| (/^(?:-(?!-)|[\u2010-\u2014])\p{Ll}{2,}/u.test(nextText) && /\p{L}$/u.test(previousText))
		|| /[([{]$/u.test(previousText)
		|| previousEndsAttachedDelimiter;
	return `${previousText}${joinsWithoutSpace ? '' : ' '}${nextText}`;
}

/**
 * Repair a rare Codex adapter presentation artifact where one grammatical
 * update arrives as several near-simultaneous ACP messages. The durable ACP
 * boundaries remain intact; only clearly continuous adjacent rows are folded.
 */
export function coalesceAgentMessageFragments(
	events: SessionEvent[],
	messages: TaskMessage[] = [],
	boundaryEventIds: ReadonlySet<number> = new Set(),
): SessionEvent[] {
	const coalesced: SessionEvent[] = [];
	let messagePoints: MessageBoundaryPoint[] | null = null;

	for (const event of events) {
		const previousIndex = coalesced.length - 1;
		const previous = coalesced[previousIndex];
		if (previous
			&& !boundaryEventIds.has(previous.id)
			&& !boundaryEventIds.has(event.id)
			&& isCodexAgentMessage(previous)
			&& isCodexAgentMessage(event)
			&& isSameAgentMessageStream(previous, event)) {
			const previousTime = serverTimestampMs(previous.created_at);
			const nextTime = serverTimestampMs(event.created_at);
			const nearSimultaneous = previousTime !== null
				&& nextTime !== null
				&& nextTime >= previousTime
				&& nextTime - previousTime <= MAX_FRAGMENT_GAP_MS;
			if (nearSimultaneous) {
				if (messagePoints === null) {
					messagePoints = buildMessageBoundaryPoints(messages);
				}
				if (!hasMessageBoundary(previousTime, nextTime, messagePoints)
					&& isClearContinuation(previous.summary, event.summary)) {
					coalesced[previousIndex] = {
						...previous,
						summary: joinFragments(previous.summary, event.summary),
						created_at: event.created_at,
					};
					continue;
				}
			}
		}

		coalesced.push(event);
	}

	return coalesced;
}
