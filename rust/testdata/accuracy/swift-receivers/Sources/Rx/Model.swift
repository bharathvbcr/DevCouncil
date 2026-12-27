import Foundation

final class JobsModel {
    var jobs: [String] = []
    var page: Page?
    func refresh() {}
}

/// Same members as `JobsModel`, unrelated.
final class PipelineModel {
    var jobs: [String] = []
    func refresh() {}
}

struct Page {
    func total() -> Int { 1 }
}

struct Sheet {
    func total() -> Int { 2 }
}

enum Client {
    static var decoder: JSONDecoder { JSONDecoder() }
    static var page: Page { Page() }
    static let shared = Session()
    static func decode(_ data: Data) -> Int { 0 }
    static func total() -> Int { 3 }
    static func close() {}
}

final class Session {
    func close() {}
}
