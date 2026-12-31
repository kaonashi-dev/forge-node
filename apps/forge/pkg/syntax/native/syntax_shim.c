// The tree-sitter calls Blood cannot make directly: callbacks, out-parameters and C strings.
// A deadline is CLOCK_MONOTONIC nanoseconds, 0 for none; a parse or a query past it stops.
#include <regex.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <tree_sitter/api.h>

static bool forge_expired(uint64_t deadline) {
  if (deadline == 0) return false;
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec >= deadline;
}

typedef struct {
  const char *text;
  uint32_t len;
  uint64_t deadline;
} ForgeSource;

static const char *forge_read(void *payload, uint32_t offset, TSPoint position, uint32_t *read) {
  (void)position;
  ForgeSource *source = payload;
  if (offset >= source->len) {
    *read = 0;
    return "";
  }
  *read = source->len - offset;
  return source->text + offset;
}

static bool forge_parse_progress(TSParseState *state) {
  return forge_expired(((ForgeSource *)state->payload)->deadline);
}

// NULL when the language cannot be loaded, the text is over 4 GiB or the deadline passed.
TSTree *forge_ts_parse(TSParser *parser, const TSLanguage *language, const char *text, size_t len, uint64_t deadline) {
  if (len > UINT32_MAX || !ts_parser_set_language(parser, language)) return NULL;
  ForgeSource source = {text, (uint32_t)len, deadline};
  TSInput input = {&source, forge_read, TSInputEncodingUTF8, NULL};
  TSParseOptions options = {&source, forge_parse_progress};
  TSTree *tree = ts_parser_parse_with_options(parser, NULL, input, options);
  if (tree == NULL) ts_parser_reset(parser);
  return tree;
}

TSQuery *forge_ts_query_new(const TSLanguage *language, const char *text, size_t len) {
  uint32_t offset = 0;
  TSQueryError error = TSQueryErrorNone;
  if (len > UINT32_MAX) return NULL;
  return ts_query_new(language, text, (uint32_t)len, &offset, &error);
}

static size_t forge_copy(const char *text, size_t len, char *out, size_t cap) {
  if (len > cap) len = cap;
  memcpy(out, text, len);
  return len;
}

size_t forge_ts_capture_name(const TSQuery *query, uint32_t index, char *out, size_t cap) {
  uint32_t len = 0;
  const char *name = ts_query_capture_name_for_id(query, index, &len);
  return name == NULL ? 0 : forge_copy(name, len, out, cap);
}

size_t forge_ts_node_type(TSNode node, char *out, size_t cap) {
  const char *kind = ts_node_type(node);
  return kind == NULL ? 0 : forge_copy(kind, strlen(kind), out, cap);
}

TSNode forge_ts_child_by_field(TSNode node, const char *name, size_t len) {
  return ts_node_child_by_field_name(node, name, (uint32_t)len);
}

uint32_t forge_ts_start_row(TSNode node) { return ts_node_start_point(node).row; }

uint64_t forge_ts_node_id(TSNode node) { return (uint64_t)(uintptr_t)node.id; }

// A text predicate the C runtime leaves to its caller: `#eq?` and `#match?`, and their `not-`
// forms, against a string or another capture.
typedef struct {
  uint32_t capture;
  bool regex;
  bool negate;
  bool against_capture;
  uint32_t other;
  const char *value;
  uint32_t value_len;
  regex_t compiled;
} ForgePredicate;

// The cursor keeps a pointer to its options, so they live as long as it does.
typedef struct {
  TSQueryCursor *cursor;
  TSQueryCursorOptions options;
  uint64_t deadline;
  bool expired;
  const TSQuery *query;
  // Per pattern: where its predicates start in `predicates`, and how many.
  uint32_t *first;
  uint32_t *count;
  ForgePredicate *predicates;
  uint32_t predicate_len;
} ForgeMatches;

static bool forge_name_is(const TSQuery *query, uint32_t id, const char *name) {
  uint32_t len = 0;
  const char *value = ts_query_string_value_for_id(query, id, &len);
  return strlen(name) == len && memcmp(value, name, len) == 0;
}

static void forge_predicates_free(ForgeMatches *m) {
  for (uint32_t i = 0; i < m->predicate_len; i++) {
    if (m->predicates[i].regex) regfree(&m->predicates[i].compiled);
  }
  free(m->predicates);
  free(m->first);
  free(m->count);
}

// False when a predicate cannot be read or its pattern does not compile: matching it then would
// answer more than the query asks.
static bool forge_predicates_load(ForgeMatches *m) {
  uint32_t patterns = ts_query_pattern_count(m->query);
  m->first = calloc(patterns + 1, sizeof(uint32_t));
  m->count = calloc(patterns + 1, sizeof(uint32_t));
  uint32_t total = 0;
  for (uint32_t p = 0; p < patterns; p++) {
    uint32_t steps = 0;
    ts_query_predicates_for_pattern(m->query, p, &steps);
    total += steps;
  }
  m->predicates = calloc(total + 1, sizeof(ForgePredicate));
  if (m->first == NULL || m->count == NULL || m->predicates == NULL) return false;
  for (uint32_t p = 0; p < patterns; p++) {
    uint32_t steps = 0;
    const TSQueryPredicateStep *step = ts_query_predicates_for_pattern(m->query, p, &steps);
    m->first[p] = m->predicate_len;
    uint32_t at = 0;
    while (at < steps) {
      uint32_t end = at;
      while (end < steps && step[end].type != TSQueryPredicateStepTypeDone) end++;
      if (end - at == 3 && step[at].type == TSQueryPredicateStepTypeString && step[at + 1].type == TSQueryPredicateStepTypeCapture) {
        const TSQuery *q = m->query;
        uint32_t op = step[at].value_id;
        bool eq = forge_name_is(q, op, "eq?"), not_eq = forge_name_is(q, op, "not-eq?");
        bool match = forge_name_is(q, op, "match?"), not_match = forge_name_is(q, op, "not-match?");
        if (eq || not_eq || match || not_match) {
          ForgePredicate *pred = &m->predicates[m->predicate_len];
          pred->capture = step[at + 1].value_id;
          pred->regex = match || not_match;
          pred->negate = not_eq || not_match;
          pred->against_capture = step[at + 2].type == TSQueryPredicateStepTypeCapture;
          if (pred->against_capture) {
            if (pred->regex) return false;
            pred->other = step[at + 2].value_id;
          } else {
            pred->value = ts_query_string_value_for_id(q, step[at + 2].value_id, &pred->value_len);
            if (pred->regex) {
              char *pattern = strndup(pred->value, pred->value_len);
              int failed = pattern == NULL || regcomp(&pred->compiled, pattern, REG_EXTENDED | REG_NOSUB);
              free(pattern);
              if (failed) {
                pred->regex = false;
                return false;
              }
            }
          }
          m->predicate_len++;
        }
      }
      at = end + 1;
    }
    m->count[p] = m->predicate_len - m->first[p];
  }
  return true;
}

static bool forge_node_text(TSNode node, const char *text, size_t len, const char **out, size_t *out_len) {
  uint32_t start = ts_node_start_byte(node), end = ts_node_end_byte(node);
  if (end > len || start > end) return false;
  *out = text + start;
  *out_len = end - start;
  return true;
}

static bool forge_holds(const ForgePredicate *pred, const TSQueryMatch *match, const char *text, size_t len) {
  for (uint16_t i = 0; i < match->capture_count; i++) {
    if (match->captures[i].index != pred->capture) continue;
    const char *node_text;
    size_t node_len;
    if (!forge_node_text(match->captures[i].node, text, len, &node_text, &node_len)) return false;
    bool ok;
    if (pred->regex) {
      char *subject = strndup(node_text, node_len);
      ok = subject != NULL && regexec(&pred->compiled, subject, 0, NULL, 0) == 0;
      free(subject);
    } else if (pred->against_capture) {
      ok = false;
      for (uint16_t j = 0; j < match->capture_count; j++) {
        if (match->captures[j].index != pred->other) continue;
        const char *other_text;
        size_t other_len;
        if (forge_node_text(match->captures[j].node, text, len, &other_text, &other_len)) {
          ok = other_len == node_len && memcmp(other_text, node_text, node_len) == 0;
        }
        break;
      }
    } else {
      ok = pred->value_len == node_len && memcmp(pred->value, node_text, node_len) == 0;
    }
    if (ok == pred->negate) return false;
  }
  return true;
}

static bool forge_query_progress(TSQueryCursorState *state) {
  ForgeMatches *matches = state->payload;
  if (forge_expired(matches->deadline)) matches->expired = true;
  return matches->expired;
}

ForgeMatches *forge_ts_matches(const TSQuery *query, TSNode node, uint64_t deadline) {
  ForgeMatches *matches = calloc(1, sizeof(ForgeMatches));
  if (matches == NULL) return NULL;
  matches->query = query;
  if (!forge_predicates_load(matches)) {
    forge_predicates_free(matches);
    free(matches);
    return NULL;
  }
  matches->cursor = ts_query_cursor_new();
  if (matches->cursor == NULL) {
    forge_predicates_free(matches);
    free(matches);
    return NULL;
  }
  matches->deadline = deadline;
  matches->options.payload = matches;
  matches->options.progress_callback = forge_query_progress;
  ts_query_cursor_exec_with_options(matches->cursor, query, node, &matches->options);
  return matches;
}

// The next match whose predicates hold over `text`, at most `cap` of its captures; -1 once there
// are no more.
int64_t forge_ts_next_match(ForgeMatches *matches, const char *text, size_t len, TSNode *nodes, size_t nodes_cap, uint32_t *indices, size_t indices_cap) {
  TSQueryMatch match;
  for (;;) {
    if (matches->expired || !ts_query_cursor_next_match(matches->cursor, &match)) return -1;
    bool holds = true;
    uint32_t from = matches->first[match.pattern_index], n = matches->count[match.pattern_index];
    for (uint32_t i = 0; i < n && holds; i++) holds = forge_holds(&matches->predicates[from + i], &match, text, len);
    if (holds) break;
  }
  size_t cap = nodes_cap < indices_cap ? nodes_cap : indices_cap;
  size_t count = match.capture_count < cap ? match.capture_count : cap;
  for (size_t i = 0; i < count; i++) {
    nodes[i] = match.captures[i].node;
    indices[i] = match.captures[i].index;
  }
  return (int64_t)count;
}

bool forge_ts_matches_expired(ForgeMatches *matches) {
  return matches->expired || forge_expired(matches->deadline);
}

void forge_ts_matches_delete(ForgeMatches *matches) {
  if (matches == NULL) return;
  ts_query_cursor_delete(matches->cursor);
  forge_predicates_free(matches);
  free(matches);
}

TSTreeCursor *forge_ts_walk(TSNode node) {
  TSTreeCursor *cursor = malloc(sizeof(TSTreeCursor));
  if (cursor != NULL) *cursor = ts_tree_cursor_new(node);
  return cursor;
}

TSNode forge_ts_walk_node(const TSTreeCursor *cursor) { return ts_tree_cursor_current_node(cursor); }

void forge_ts_walk_delete(TSTreeCursor *cursor) {
  if (cursor == NULL) return;
  ts_tree_cursor_delete(cursor);
  free(cursor);
}

uint64_t forge_ts_now(void) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec;
}
