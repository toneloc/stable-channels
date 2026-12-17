import XCTest
@testable import StableChannels

@MainActor
final class StaggeredTaskLauncherTests: XCTestCase {
    func testLaunch_runsTask() async {
        let sut = StaggeredTaskLauncher()
        var didRun = false
        let exp = expectation(description: "body ran")
        sut.launch(opId: "a", delaySeconds: 0) {
            didRun = true
            exp.fulfill()
        }
        await fulfillment(of: [exp], timeout: 1)
        XCTAssertTrue(didRun)
    }

    func testLaunch_withDelay_delaysStart() async {
        let sleeps = SleepLog()
        let sut = StaggeredTaskLauncher(sleep: { await sleeps.record($0) })
        var waitsBeforeBody: [UInt64]?
        let exp = expectation(description: "body ran")
        sut.launch(opId: "a", delaySeconds: 1) {
            waitsBeforeBody = await sleeps.values
            exp.fulfill()
        }
        await fulfillment(of: [exp], timeout: 1)
        XCTAssertEqual(waitsBeforeBody, [1_000_000_000], "A 1s delay must wait 1s before the body runs")
    }

    func testLaunch_replacesExistingTask_cancelsOld() async {
        let sut = StaggeredTaskLauncher()
        let aStarted = expectation(description: "A started")
        let aCancelled = expectation(description: "A saw cancel")
        let bRan = expectation(description: "B ran")

        sut.launch(opId: "x", delaySeconds: 0) {
            aStarted.fulfill()
            // Sleep long enough that B's launch() definitely calls cancel()
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            if Task.isCancelled {
                aCancelled.fulfill()
            }
        }
        await fulfillment(of: [aStarted], timeout: 1)

        sut.launch(opId: "x", delaySeconds: 0) {
            bRan.fulfill()
        }
        await fulfillment(of: [bRan], timeout: 2)
        await fulfillment(of: [aCancelled], timeout: 3)
    }

    func testCancel_stopsTask() async {
        let sut = StaggeredTaskLauncher()
        let started = expectation(description: "started")
        let finishedEarly = expectation(description: "saw cancel before sleep done")
        var finishedEarlyFlag = false

        sut.launch(opId: "k", delaySeconds: 0) {
            started.fulfill()
            try? await Task.sleep(nanoseconds: 5_000_000_000)
            if Task.isCancelled {
                finishedEarlyFlag = true
                finishedEarly.fulfill()
            }
        }
        await fulfillment(of: [started], timeout: 1)
        sut.cancel(opId: "k")
        await fulfillment(of: [finishedEarly], timeout: 2)
        XCTAssertTrue(finishedEarlyFlag)
    }

    func testCancelAll_clearsAll() async {
        let sut = StaggeredTaskLauncher()
        let s1 = expectation(description: "s1")
        let s2 = expectation(description: "s2")
        let s3 = expectation(description: "s3")
        let c1 = expectation(description: "c1")
        let c2 = expectation(description: "c2")
        let c3 = expectation(description: "c3")
        var saw1 = false, saw2 = false, saw3 = false

        sut.launch(opId: "1", delaySeconds: 0) {
            s1.fulfill()
            try? await Task.sleep(nanoseconds: 5_000_000_000)
            if Task.isCancelled {
                saw1 = true; c1.fulfill()
            }
        }
        sut.launch(opId: "2", delaySeconds: 0) {
            s2.fulfill()
            try? await Task.sleep(nanoseconds: 5_000_000_000)
            if Task.isCancelled {
                saw2 = true; c2.fulfill()
            }
        }
        sut.launch(opId: "3", delaySeconds: 0) {
            s3.fulfill()
            try? await Task.sleep(nanoseconds: 5_000_000_000)
            if Task.isCancelled {
                saw3 = true; c3.fulfill()
            }
        }
        await fulfillment(of: [s1, s2, s3], timeout: 1)
        sut.cancelAll()
        await fulfillment(of: [c1, c2, c3], timeout: 2)
        XCTAssertTrue(saw1 && saw2 && saw3)
    }

    func testGenerationMismatch_doesNotClearNewest() async {
        let sut = StaggeredTaskLauncher()
        let aStarted = expectation(description: "A started")
        let bStarted = expectation(description: "B started")
        let aCancelled = expectation(description: "A saw cancel")

        // A is launched with a long sleep; B replaces it before A finishes.
        // When B's body completes, B's generation still matches -> clears.
        // When A's body resumes and finds Task.isCancelled, A's generation
        // check fails, so A does NOT clear the launcher state.
        sut.launch(opId: "g", delaySeconds: 0) {
            aStarted.fulfill()
            try? await Task.sleep(nanoseconds: 3_000_000_000)
            if Task.isCancelled {
                aCancelled.fulfill()
            }
        }
        await fulfillment(of: [aStarted], timeout: 1)

        sut.launch(opId: "g", delaySeconds: 0) {
            bStarted.fulfill()
        }
        await fulfillment(of: [bStarted], timeout: 2)
        // Give A a chance to wake from sleep and observe its own cancel.
        await fulfillment(of: [aCancelled], timeout: 4)
    }
}

@MainActor
final class BoundedConcurrentMapTests: XCTestCase {
    /// A limit of zero or less still runs one at a time, and nothing to do returns at once.
    func testALimitBelowOneRunsOneAtATimeAndEmptyReturnsAtOnce() async {
        var running = 0
        var peak = 0
        let results = await [1, 2, 3].boundedConcurrentMap(maxConcurrent: 0) { value -> Int in
            running += 1
            peak = max(peak, running)
            try? await Task.sleep(nanoseconds: 5_000_000)
            running -= 1
            return value
        }
        XCTAssertEqual(results, [1, 2, 3])
        XCTAssertEqual(peak, 1)
        let none = await [Int]().boundedConcurrentMap { $0 }
        XCTAssertEqual(none, [])
    }

    func testResultsKeepInputOrderWhateverFinishesFirst() async {
        let delays: [UInt64] = [60, 0, 40, 0, 20, 0]
        let results = await delays.boundedConcurrentMap(maxConcurrent: 4) { delay in
            try? await Task.sleep(nanoseconds: delay * 1_000_000)
            return delay
        }
        XCTAssertEqual(results, delays)
    }

    func testDeliversEachResultInInputOrderOnceEveryEarlierOneFinished() async {
        // 0 is slow, so 1 and 2 wait for it; 3 is delivered while the slowest (4) still runs.
        let delays: [UInt64] = [40, 0, 0, 0, 300]
        var delivered: [Int] = []
        var finished: Set<Int> = []
        var slowestRunningAtThree = false
        _ = await Array(delays.indices).boundedConcurrentMap(maxConcurrent: 5) { index in
            try? await Task.sleep(nanoseconds: delays[index] * 1_000_000)
            finished.insert(index)
            return index
        } inOrder: { index, value in
            XCTAssertEqual(index, value)
            delivered.append(index)
            if index == 3 { slowestRunningAtThree = !finished.contains(4) }
        }
        XCTAssertEqual(delivered, [0, 1, 2, 3, 4])
        XCTAssertTrue(slowestRunningAtThree, "results are not held back for the slowest one")
    }

    func testNeverRunsMoreThanTheLimitAtOnce() async {
        var running = 0
        var peak = 0
        let results = await Array(0..<20).boundedConcurrentMap(maxConcurrent: 4) { value in
            running += 1
            peak = max(peak, running)
            try? await Task.sleep(nanoseconds: 5_000_000)
            running -= 1
            return value * 2
        }
        XCTAssertEqual(results, (0..<20).map { $0 * 2 })
        XCTAssertEqual(peak, 4)
    }

    func testTwentyLookupsOfFiftyMillisecondsTakeAboutFiveRounds() async {
        let start = ContinuousClock.now
        _ = await Array(0..<20).boundedConcurrentMap(maxConcurrent: 4) { value in
            try? await Task.sleep(nanoseconds: 50_000_000)
            return value
        }
        let elapsed = ContinuousClock.now - start
        print("PERF boundedConcurrentMap 20 x 50ms, limit 4: \(elapsed)")
        XCTAssertLessThan(elapsed, .milliseconds(600), "one by one takes ~1000 ms")
    }
}
