import Foundation

final class JobsChecks {
    private func model(_ seed: Int) -> JobsModel { JobsModel() }
    private func rig() throws -> (model: JobsModel, sheet: Sheet) { (JobsModel(), Sheet()) }

    /// `model(_:)` is this class's own helper; `PipelineChecks` has another.
    func helperMethod() {
        let m = model(1)
        m.refresh()
    }

    func helperField() -> Int {
        let m = model(1)
        return m.jobs.count
    }

    func helperOptionalField() -> Int {
        let m = model(1)
        guard let page = m.page else { return 0 }
        return page.total()
    }

    func nestedHelper() {
        func model(_ seed: Int) -> PipelineModel { PipelineModel() }
        let m = model(1)
        m.refresh()
    }

    func tupleHelper() throws {
        let (m, _) = try rig()
        m.refresh()
    }
}

final class PipelineChecks {
    private func model(_ seed: Int) -> PipelineModel { PipelineModel() }

    func helperMethod() {
        let m = model(1)
        m.refresh()
    }
}

func headExternal(_ data: Data) throws -> Int {
    try Client.decoder.decode(Int.self, from: data)
}

func headOther() -> Int {
    Client.page.total()
}

func headShared() {
    Client.shared.close()
}

func headOwn(_ data: Data) -> Int {
    Client.decode(data)
}
