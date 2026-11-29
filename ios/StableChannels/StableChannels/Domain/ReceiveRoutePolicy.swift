import Foundation

enum ReceiveRoute: Equatable {
    case jitChannel, existingChannel
}

enum ReceiveRoutePolicy {
    static func route(presence: ChannelPresence) -> ReceiveRoute {
        switch presence {
        case .none, .opening:
            return .jitChannel
        case .readyUnconfirmed, .readyConfirmed:
            return .existingChannel
        }
    }
}
