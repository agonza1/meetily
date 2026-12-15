"use client";

import type { SpeakerText, Transcript, TranscriptSegmentData } from '@/types';
import { TranscriptEditor, type RememberedCorrection } from './TranscriptEditor';
import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { VirtualizedTranscriptView } from '@/components/VirtualizedTranscriptView';
import { TranscriptButtonGroup } from './TranscriptButtonGroup';
import { useMemo, useState, useEffect, useRef } from 'react';
import { SpeakerControls } from './SpeakerControls';
import type { SpeakerNames } from './SpeakerPassages';

interface TranscriptPanelProps {
  transcripts: Transcript[];
  isSummaryGenerating?: boolean;
  onCopyTranscript: () => void;
  onOpenMeetingFolder: () => Promise<void>;
  isRecording: boolean;
  hasRecording?: boolean;
  disableAutoScroll?: boolean;

  // Optional pagination props (when using virtualization)
  usePagination?: boolean;
  segments?: TranscriptSegmentData[];
  hasMore?: boolean;
  isLoadingMore?: boolean;
  totalCount?: number;
  loadedCount?: number;
  onLoadMore?: () => void;

  // Retranscription props
  meetingId?: string;
  meetingFolderPath?: string | null;
  onRefetchTranscripts?: () => Promise<void>;
  onEditingChange?: (editing: boolean) => void;
  onTranscriptChange?: () => void;
}

export function TranscriptPanel({
  transcripts,
  isSummaryGenerating = false,
  onCopyTranscript,
  onOpenMeetingFolder,
  isRecording,
  hasRecording,
  disableAutoScroll = false,
  usePagination = false,
  segments,
  hasMore,
  isLoadingMore,
  totalCount,
  loadedCount,
  onLoadMore,
  meetingId,
  meetingFolderPath,
  onRefetchTranscripts,
  onEditingChange,
  onTranscriptChange,
}: TranscriptPanelProps) {
  const [editing, setEditing] = useState<TranscriptSegmentData | null>(null);
  const [edits, setEdits] = useState<Record<string, string>>({});
  const [speakerNames, setSpeakerNames] = useState<SpeakerNames>();
  const [speakerEdits, setSpeakerEdits] = useState<Record<string, SpeakerText[]>>({});
  const [speakerSaving, setSpeakerSaving] = useState(false);
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  useEffect(() => { onEditingChange?.(editing !== null); }, [editing, onEditingChange]);
  async function refreshRows() {
    await onRefetchTranscripts?.();
    if (mounted.current) setSpeakerEdits({});
  }
  async function refetch() {
    onTranscriptChange?.();
    await refreshRows();
  }
  async function assignSpeaker(transcriptId: string, speakerId: string | null, passageKey?: string, name?: string) {
    if (!meetingId || speakerSaving) throw new Error('Another speaker change is still saving.');
    setSpeakerSaving(true);
    try {
      const groups = await invoke<SpeakerText[]>('speaker_assign', { meetingId, transcriptId, speakerId, passageKey, name });
      if (mounted.current) setSpeakerEdits(current => ({ ...current, [transcriptId]: groups }));
    } finally {
      if (mounted.current) setSpeakerSaving(false);
    }
  }
  async function save(text: string, remember?: RememberedCorrection) {
    if (!editing || !meetingId) return;
    await invoke('api_update_transcript', { meetingId, transcriptId: editing.id, originalText: editing.text, text, remember });
    if (!mounted.current) return;
    setEdits(current => ({ ...current, [editing.id]: text }));
    toast.success(remember ? 'Transcript saved and correction remembered.' : 'Transcript saved. Regenerate the summary to include corrections.');
    try { await refetch(); }
    catch { toast.warning('Transcript saved. Reopen this meeting to refresh the transcript.'); }
  }
  const convertedSegments = useMemo(() => {
    const rows = usePagination && segments ? segments : transcripts.map(t => ({
      id: t.id,
      timestamp: t.audio_start_time ?? 0,
      endTime: t.audio_end_time,
      text: t.text,
      speakerText: t.speaker_text,
      speakerWordStarts: t.speaker_word_starts,
      confidence: t.confidence,
    }));
    return rows.map(row => {
      const text = edits[row.id] ?? row.text;
      const groups = speakerEdits[row.id] ?? row.speakerText;
      if (text === row.text && groups === row.speakerText) return row;
      const manual = groups?.length === 1 && groups[0].manual ? groups[0] : undefined;
      const speakerText = manual ? [{ ...manual, text }]
        : groups?.map(group => group.text).join('') === text ? groups : undefined;
      return {
        ...row, text, speakerText,
        speakerWordStarts: text === row.text ? row.speakerWordStarts : undefined,
      };
    });
  }, [transcripts, usePagination, segments, edits, speakerEdits]);

  return (
    <div className="flex h-full min-w-0 w-full bg-white flex-col relative @container">
      {/* Title area */}
      <div className="p-4 border-b border-gray-200">
        <TranscriptButtonGroup
          transcriptCount={usePagination ? (totalCount ?? convertedSegments.length) : (transcripts?.length || 0)}
          onCopyTranscript={onCopyTranscript}
          onOpenMeetingFolder={onOpenMeetingFolder}
          meetingId={meetingId}
          meetingFolderPath={meetingFolderPath}
          onRefetchTranscripts={refetch}
        />
        {meetingId && <SpeakerControls key={meetingId} meetingId={meetingId} isRecording={isRecording} onLabelsChanged={refreshRows} onSpeakerNamesChanged={setSpeakerNames} />}
      </div>

      {/* Transcript content - use virtualized view for better performance */}
      <div className="flex-1 min-h-0 overflow-hidden pb-4">
        <VirtualizedTranscriptView
          segments={convertedSegments}
          savedMeetingLayout={!isRecording}
          hasRecording={hasRecording}
          speakerAssignment={meetingId && !isRecording && speakerNames && Object.keys(speakerNames.saved).length ? {
            names: speakerNames, saving: speakerSaving, assign: assignSpeaker,
            rename: (speakerId, name) => invoke('speaker_rename', { meetingId, speakerId, name }),
          } : undefined}
          onEdit={meetingId && !isRecording && !isSummaryGenerating ? setEditing : undefined}
          isRecording={isRecording}
          isPaused={false}
          isProcessing={false}
          isStopping={false}
          enableStreaming={false}
          showConfidence={true}
          disableAutoScroll={disableAutoScroll}
          hasMore={hasMore}
          isLoadingMore={isLoadingMore}
          totalCount={totalCount}
          loadedCount={loadedCount}
          onLoadMore={onLoadMore}
        />
      </div>

      {editing && <TranscriptEditor key={editing.id} segment={editing} onSave={save} onCancel={() => setEditing(null)} />}
    </div>
  );
}
