import SafariServices
import os.log

final class SafariWebExtensionHandler: NSObject, NSExtensionRequestHandling {
    private static let logger = OSLog(
        subsystem: "com.lipphardt.suzaku.safari-mac.extension",
        category: "WebExtension"
    )

    func beginRequest(with context: NSExtensionContext) {
        let request = context.inputItems.first as? NSExtensionItem

        let hasProfile: Bool
        if #available(macOS 14.0, *) {
            hasProfile = (request?.userInfo?[SFExtensionProfileKey] as? UUID) != nil
        } else {
            hasProfile = (request?.userInfo?["profile"] as? UUID) != nil
        }

        let hasMessage = request?.userInfo?[SFExtensionMessageKey] != nil

        // Never log message payloads, URLs, credentials, or user content.
        os_log(
            .default,
            log: Self.logger,
            "Handled Safari native message request (hasMessage: %{public}@, hasProfile: %{public}@)",
            hasMessage ? "true" : "false",
            hasProfile ? "true" : "false"
        )

        let response = NSExtensionItem()
        response.userInfo = [SFExtensionMessageKey: ["ok": true]]
        context.completeRequest(returningItems: [response], completionHandler: nil)
    }
}
