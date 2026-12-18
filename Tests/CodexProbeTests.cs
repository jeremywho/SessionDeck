using Xunit;

namespace SessionDeck.Tests;

public class CodexProbeTests
{
    [Fact]
    public void First_confirmed_unowned_result_marks_a_miss_but_retains_the_session()
    {
        bool forget = CodexScanner.ShouldForgetAfterVerification(
            FileOwnerState.Unowned, previousMisses: 0, out int nextMisses);

        Assert.False(forget);
        Assert.Equal(1, nextMisses);
    }

    [Fact]
    public void Second_confirmed_unowned_result_forgets_the_session()
    {
        bool forget = CodexScanner.ShouldForgetAfterVerification(
            FileOwnerState.Unowned, previousMisses: 1, out int nextMisses);

        Assert.True(forget);
        Assert.Equal(2, nextMisses);
    }

    [Fact]
    public void Indeterminate_result_retains_owner_and_does_not_count_as_a_miss()
    {
        bool forget = CodexScanner.ShouldForgetAfterVerification(
            FileOwnerState.Indeterminate, previousMisses: 1, out int nextMisses);

        Assert.False(forget);
        Assert.Equal(1, nextMisses);
    }

    [Fact]
    public void Owned_result_clears_an_existing_miss()
    {
        bool forget = CodexScanner.ShouldForgetAfterVerification(
            FileOwnerState.Owned, previousMisses: 1, out int nextMisses);

        Assert.False(forget);
        Assert.Equal(0, nextMisses);
    }

    [Fact]
    public void Indeterminate_owner_result_preserves_restart_manager_diagnostics()
    {
        var result = FileOwnerResult.Indeterminate("list", 234);

        Assert.Equal(FileOwnerState.Indeterminate, result.State);
        Assert.Equal("list", result.ErrorStage);
        Assert.Equal(234, result.ErrorCode);
        Assert.Equal(0, result.Pid);
    }

    [Theory]
    [InlineData((int)FileOwnerState.Owned, true)]
    [InlineData((int)FileOwnerState.Unowned, true)]
    [InlineData((int)FileOwnerState.Indeterminate, false)]
    public void Only_conclusive_candidate_results_are_cached(int state, bool expected)
    {
        Assert.Equal(expected, CodexScanner.ShouldCacheCandidateResult((FileOwnerState)state));
    }

    [Fact]
    public void Unowned_candidate_batch_eliminates_all_files_in_one_call_per_batch()
    {
        var candidates = Enumerable.Range(0, 40).Select(i => ($"rollout-{i}.jsonl", (long)(100 + i))).ToList();
        int budget = 10;
        int batchCalls = 0, singleCalls = 0;
        var results = new Dictionary<string, FileOwnerResult>();

        CodexScanner.ProbeCandidates(
            candidates,
            ref budget,
            _ => { batchCalls++; return FileOwnerResult.Unowned(); },
            _ => { singleCalls++; return FileOwnerResult.Unowned(); },
            (path, _, result) => results[path] = result,
            batchSize: 32);

        Assert.Equal(2, batchCalls);
        Assert.Equal(0, singleCalls);
        Assert.Equal(8, budget);
        Assert.Equal(40, results.Count);
        Assert.All(results.Values, r => Assert.Equal(FileOwnerState.Unowned, r.State));
    }

    [Fact]
    public void Owned_candidate_batch_bisects_to_find_the_exact_owner_in_logarithmic_calls()
    {
        var candidates = Enumerable.Range(0, 32).Select(i => ($"rollout-{i}.jsonl", (long)(100 + i))).ToList();
        const string ownedPath = "rollout-19.jsonl";
        int budget = 24;
        int batchCalls = 0, singleCalls = 0;
        var results = new Dictionary<string, FileOwnerResult>();

        CodexScanner.ProbeCandidates(
            candidates,
            ref budget,
            paths =>
            {
                batchCalls++;
                return paths.Contains(ownedPath) ? FileOwnerResult.Owned(4242) : FileOwnerResult.Unowned();
            },
            path =>
            {
                singleCalls++;
                return path == ownedPath ? FileOwnerResult.Owned(4242) : FileOwnerResult.Unowned();
            },
            (path, _, result) => results[path] = result,
            batchSize: 32);

        Assert.True(batchCalls + singleCalls <= 12, $"Expected <= 12 total calls, got {batchCalls} batch + {singleCalls} single");
        Assert.Equal(32, results.Count);
        Assert.Equal(FileOwnerState.Owned, results[ownedPath].State);
        Assert.Equal(4242, results[ownedPath].Pid);
        Assert.Equal(31, results.Values.Count(r => r.State == FileOwnerState.Unowned));
    }

    [Fact]
    public void Batch_register_error_falls_back_to_single_file_probing()
    {
        var candidates = Enumerable.Range(0, 4).Select(i => ($"rollout-{i}.jsonl", (long)i)).ToList();
        int budget = 10;
        int singleCalls = 0;
        var results = new Dictionary<string, FileOwnerResult>();

        CodexScanner.ProbeCandidates(
            candidates,
            ref budget,
            _ => FileOwnerResult.Indeterminate("register", 5),
            path =>
            {
                singleCalls++;
                return path == "rollout-2.jsonl" ? FileOwnerResult.Owned(9001) : FileOwnerResult.Unowned();
            },
            (path, _, result) => results[path] = result,
            batchSize: 32);

        Assert.Equal(4, singleCalls);
        Assert.Equal(FileOwnerState.Owned, results["rollout-2.jsonl"].State);
        Assert.Equal(9001, results["rollout-2.jsonl"].Pid);
    }

    [Fact]
    public void Restart_manager_start_failure_aborts_the_pass_without_single_file_retries()
    {
        var candidates = Enumerable.Range(0, 64).Select(i => ($"rollout-{i}.jsonl", (long)i)).ToList();
        int budget = 10;
        int batchCalls = 0, singleCalls = 0;
        var results = new Dictionary<string, FileOwnerResult>();

        CodexScanner.ProbeCandidates(
            candidates,
            ref budget,
            _ => { batchCalls++; return FileOwnerResult.Indeterminate("start", 353); },
            _ => { singleCalls++; return FileOwnerResult.Unowned(); },
            (path, _, result) => results[path] = result,
            batchSize: 32);

        Assert.Equal(1, batchCalls);
        Assert.Equal(0, singleCalls);
        Assert.Equal(32, results.Count);
        Assert.All(results.Values, r => Assert.Equal(FileOwnerState.Indeterminate, r.State));
    }

    [Fact]
    public void Growth_since_last_verification_skips_restart_manager_recheck()
    {
        var verifiedAt = new DateTime(2026, 12, 18, 12, 0, 0, DateTimeKind.Utc);
        var verified = new Dictionary<string, DateTime> { ["a"] = verifiedAt };
        var grewAfter = new Dictionary<string, DateTime> { ["a"] = verifiedAt.AddSeconds(10) };
        var grewBefore = new Dictionary<string, DateTime> { ["a"] = verifiedAt.AddSeconds(-10) };

        Assert.True(CodexScanner.WasWrittenSinceVerified("a", verified, grewAfter));
        Assert.False(CodexScanner.WasWrittenSinceVerified("a", verified, grewBefore));
        Assert.False(CodexScanner.WasWrittenSinceVerified("missing", verified, grewAfter));
    }
}
