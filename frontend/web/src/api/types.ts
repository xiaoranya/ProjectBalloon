export interface FieldError {
  field: string;
  message: string;
}

export interface ApiErrorBody {
  code?: string;
  message?: string;
  fieldErrors?: FieldError[];
}

export interface PageResponse<T> {
  content: T[];
  page: number;
  size: number;
  totalElements: number;
  totalPages: number;
}

export type UserType = 'TEAM' | 'INDIVIDUAL' | 'SUPER_ADMIN' | 'STAFF';

export type PermissionCode =
  | 'CONTEST_MANAGE'
  | 'CLARIFICATION_MANAGE'
  | 'PRINTING_MANAGE'
  | 'BALLOON_MANAGE'
  | 'RESOLVER_MANAGE'
  | 'AWARD_MANAGE'
  | 'SCREEN_MANAGE'
  | 'LIVE_MANAGE';

export type StaffUserType = Exclude<UserType, 'TEAM' | 'INDIVIDUAL'>;

export interface AuditLogResponse {
  id: number;
  actorUserId: number | null;
  action: string;
  targetType: string | null;
  targetId: string | null;
  requestIp: string | null;
  result: string;
  createdAt: string;
}

export interface RealtimeOutboxHealth {
  pending: number;
  failed: number;
  redisConnected?: boolean;
}

export interface WorkerFleetHealth {
  online: number;
  stale: number;
  capacity: number;
  activeTasks: number;
}

export interface RabbitMqHealth {
  status: 'up' | 'down';
  queuedTasks: number;
  queuedResults: number;
  deadTasks: number;
}

export interface JudgeDispatchHealth {
  pending: number;
  failed: number;
  workers: WorkerFleetHealth;
  rabbitmq?: RabbitMqHealth;
}

export interface DependencyHealth {
  status: 'up' | 'down';
}

export interface ObjectCleanupHealth {
  pending: number;
  failed: number;
  missingReferences: number;
}

export interface HealthResponse {
  status: 'up' | 'down';
  service: string;
  time: string;
  realtimeOutbox?: RealtimeOutboxHealth;
  /** Readiness probe of the shared Redis handle (sessions, rate limits, outbox). */
  redis?: DependencyHealth;
  judgeDispatch?: JudgeDispatchHealth;
  objectStorage?: DependencyHealth;
  objectCleanup?: ObjectCleanupHealth;
  cups?: DependencyHealth;
}

export interface ContestManagementScopeResponse {
  userId: number;
  username: string;
  displayName: string;
  enabled: boolean;
  contestIds: number[];
}

export interface CurrentUserResponse {
  id: number;
  username: string;
  displayName: string;
  userType: UserType;
  permissions: PermissionCode[];
  passwordResetRequired: boolean;
  competition?: CompetitionSessionResponse;
}

export interface CompetitionSessionResponse {
  contestId: number;
  contestName: string;
  workstationId: number;
  seatNo: string;
}

export interface DeploymentInfo {
  mode: 'standard' | 'competition';
  activeContest: { id: number; name: string; startAt: string; endAt: string } | null;
}

export interface StaffAccountResponse {
  id: number;
  username: string;
  displayName: string;
  userType: StaffUserType;
  permissions: PermissionCode[];
  enabled: boolean;
  passwordResetRequired: boolean;
  lastLoginAt: string | null;
  createdAt: string;
  updatedAt: string;
}

export type ContestStatus = 'DRAFT' | 'FROZEN_CONFIG' | 'RUNNING' | 'PAUSED' | 'ENDED' | 'ARCHIVED';
export type ContestVisibility = 'PUBLIC' | 'PRIVATE';

export interface ContestResponse {
  id: number;
  name: string;
  status: ContestStatus;
  visibility: ContestVisibility;
  startAt: string | null;
  endAt: string | null;
  freezeAt: string | null;
  scoreboardRevealedAt: string | null;
  version: number;
  createdAt: string;
  updatedAt: string;
  deletedAt: string | null;
}

export interface ContestExtensionResponse {
  contestId: number;
  previousEndAt: string;
  endAt: string;
  version: number;
  updatedAt: string;
}

export interface LifecycleTransitionResponse {
  contestId: number;
  from: ContestStatus;
  to: ContestStatus;
  version: number;
  transitionedAt: string;
}

export interface TeamResponse {
  id: number;
  name: string;
  school: string | null;
  seatNo: string | null;
  groupName: string | null;
  star: boolean;
  version: number;
  account: {
    userId: number;
    username: string;
    enabled: boolean;
    passwordResetRequired: boolean;
  } | null;
  deletedAt: string | null;
  createdAt: string;
  updatedAt: string;
}

export interface ContestTeamResponse {
  id: number;
  contestId: number;
  teamId: number;
  teamName: string;
  participationType: 'OFFICIAL' | 'STAR' | 'PRACTICE';
  groupName: string | null;
  createdAt: string;
}

export type JudgeLanguage = 'c' | 'cpp' | 'java' | 'go' | 'rust' | 'python' | 'output';
export type ProblemAttachmentKind = 'SAMPLE' | 'SUPPLEMENT';

export interface ProblemResponse {
  id: number;
  slug: string;
  title: string;
  timeLimitMs: number;
  memoryLimitMb: number;
  outputLimitKb: number;
  languages: JudgeLanguage[];
  testdataVersion: number;
  testdataSha256: string | null;
  defaultLangCode: string;
  createdBy: number | null;
  version: number;
  createdAt: string;
  updatedAt: string;
  judgeMode: 'STANDARD' | 'INTERACTIVE' | 'OUTPUT_ONLY';
  interactorConfigured: boolean;
  interactorSha256: string | null;
}

export interface ProblemStatementResponse {
  problemId: number;
  langCode: string;
  body: string;
  renderedHtml: string;
  updatedAt: string;
}

export interface ProblemAttachmentResponse {
  id: number;
  problemId: number;
  kind: ProblemAttachmentKind;
  originalFilename: string;
  contentType: string | null;
  bytes: number;
  sha256: string;
  createdAt: string;
}

export interface ProblemTestdataResponse {
  problemId: number;
  version: number;
  caseCount: number | null;
  bytes: number | null;
  sha256: string;
  createdAt: string;
}

/**
 * Flattened (no `extends`) so the field set is compared against the OpenAPI
 * schema of the same name by openapi-diff, which scans plain interface bodies.
 */
export interface ProblemTestdataVersionResponse {
  problemId: number;
  version: number;
  caseCount: number | null;
  bytes: number | null;
  sha256: string;
  createdAt: string;
  uploadedByUserId: number | null;
  active: boolean;
}

/** Paginated testdata version history (P3-039): hasMore reports a longer one. */
export interface ProblemTestdataVersionsResponse {
  items: ProblemTestdataVersionResponse[];
  hasMore: boolean;
}

export interface RejudgeResponse {
  submissionId: number;
  previousJudgementId: string;
  judgementId: string;
  status: string;
  queuedAt: string;
}

export interface PublishedStatementResponse {
  langCode: string;
  renderedHtml: string;
  updatedAt: string;
}

export interface ContestProblemResponse {
  contestId: number;
  problemId: number;
  alias: string;
  displayOrder: number;
  color: string | null;
  createdAt: string;
}

export interface ContestProblem extends Omit<ContestProblemResponse, 'createdAt'> {
  slug: string;
  title: string;
  timeLimitMs: number;
  memoryLimitMb: number;
  outputLimitKb: number;
  languages: string[];
  statement: PublishedStatementResponse | null;
}

/**
 * submissions.status now carries only the judging lifecycle; the outcome is
 * submissions.verdict (null until the lifecycle reaches COMPLETED).
 */
export type SubmissionLifecycleStatus = 'PENDING' | 'JUDGING' | 'COMPLETED';

export type SubmissionVerdict =
  | 'ACCEPTED'
  | 'WRONG_ANSWER'
  | 'COMPILE_ERROR'
  | 'RUNTIME_ERROR'
  | 'TIME_LIMIT_EXCEEDED'
  | 'MEMORY_LIMIT_EXCEEDED'
  | 'OUTPUT_LIMIT_EXCEEDED'
  | 'SYSTEM_ERROR'
  | 'CANCELLED';

export interface SubmitResponse {
  submissionId: number;
  judgementId: string;
  status: SubmissionLifecycleStatus;
  submittedAt: string;
}

export interface SubmissionSummary {
  id: number;
  contestId: number;
  problemId: number;
  problemAlias: string;
  teamId: number;
  teamName: string;
  language: string;
  sourceSizeBytes: number;
  status: SubmissionLifecycleStatus;
  submittedAt: string;
  judgedAt: string | null;
  activeJudgementId: string | null;
  verdict: SubmissionVerdict | null;
  totalTimeMs: number | null;
  peakMemoryKb: number | null;
  scoreMilli: number | null;
}

export interface SimilarityGroupResponse {
  problemId: number;
  language: string;
  fingerprint: string;
  submissionIds: number[];
  teamIds: number[];
  submissionCount: number;
}

export interface SimilarityPairResponse {
  problemId: number;
  language: string;
  submissionId: number;
  teamId: number;
  otherSubmissionId: number;
  otherTeamId: number;
  hammingDistance: number;
  similarityPercent: number;
}

export interface SimilarityBackfillResponse {
  scanned: number;
  updated: number;
  failed: number;
}

export interface RunDetail {
  testIndex: number;
  verdict: string | null;
  timeMs: number | null;
  memoryKb: number | null;
  exitCode: number | null;
  stderrTail: string | null;
}

export interface JudgementDetail {
  id: string;
  verdict: string | null;
  totalTimeMs: number | null;
  peakMemoryKb: number | null;
  compileLog: string | null;
  workerId: string | null;
  startedAt: string | null;
  completedAt: string | null;
  createdAt: string;
  version: number;
  superseded: boolean;
  active: boolean;
  scoreMilli: number | null;
  runs: RunDetail[];
  subtaskScores: JudgementSubtaskScore[];
}

export interface JudgementSubtaskScore {
  subtaskKey: string;
  name: string;
  scoreMilli: number;
  maxScoreMilli: number;
  passedTests: number;
  totalTests: number;
}

export interface SubmissionDetail extends SubmissionSummary {
  source: string;
  sourceSha256: string | null;
  judgements: JudgementDetail[];
}

export interface ScoreboardProblem {
  problemId: number;
  alias: string;
  displayOrder: number;
  firstBloodTeamId: number | null;
  firstBloodAt: string | null;
}

export interface ScoreboardCell {
  problemId: number;
  wrongAttempts: number;
  solved: boolean;
  solvedAt: string | null;
  penaltyMinutes: number;
  scoreMilli: number;
  firstBlood: boolean;
}

export interface ScoreboardRow {
  rank: number;
  officialRank: number | null;
  teamId: number;
  teamName: string;
  school: string | null;
  participationType: string;
  groupName: string | null;
  isStar: boolean;
  solvedCount: number;
  penaltyMinutes: number;
  totalScoreMilli: number;
  lastSolvedAt: string | null;
  problems: ScoreboardCell[];
}

export interface ScoreboardResponse {
  contestId: number;
  variant: string;
  frozen: boolean;
  scoringMode: 'ICPC' | 'OI' | 'IOI';
  scoreAggregation: 'BEST' | 'LAST';
  generatedAt: string;
  problems: ScoreboardProblem[];
  rows: ScoreboardRow[];
}
