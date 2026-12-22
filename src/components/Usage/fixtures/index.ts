import type { AnalyticsQuery, UsageAnalytics } from '../../../assistant/usage';
import daily from './daily.json';
import otherWithGaps from './other-with-gaps.json';
import providerByModel from './provider-by-model.json';
import taskWithSubtasks from './task-with-subtasks.json';

// The report contract as data. The Rust report test reads the same files.
type Fixture = { query: AnalyticsQuery; report: UsageAnalytics };
export const fixtures = { daily, otherWithGaps, providerByModel, taskWithSubtasks } as unknown as
  Record<'daily' | 'otherWithGaps' | 'providerByModel' | 'taskWithSubtasks', Fixture>;
