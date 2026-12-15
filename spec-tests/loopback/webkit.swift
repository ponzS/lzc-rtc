// Execute just the local receiver in a separate ephemeral WebKit process.
import Cocoa
import WebKit

@MainActor final class Receiver: NSObject, WKScriptMessageHandler {
    var window: NSWindow!

    func start(_ url: URL) {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.mediaTypesRequiringUserActionForPlayback = []
        config.userContentController.add(self, name: "report")
        let web = WKWebView(frame: NSRect(x: 0, y: 0, width: 800, height: 600), configuration: config)
        window = NSWindow(contentRect: web.frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.contentView = web
        window.setFrameOrigin(NSPoint(x: -2000, y: -2000))
        window.orderFront(nil)
        web.load(URLRequest(url: url))
        DispatchQueue.main.asyncAfter(deadline: .now() + 15) { exit(3) }
    }

    func userContentController(_ c: WKUserContentController, didReceive m: WKScriptMessage) {
        print(m.body)
        exit(0)
    }
}

MainActor.assumeIsolated {
    guard CommandLine.arguments.count == 2, let url = URL(string: CommandLine.arguments[1]),
          url.host == "127.0.0.1" && url.scheme == "http" else { exit(2) }
    let application = NSApplication.shared
    application.setActivationPolicy(.accessory)
    let receiver = Receiver()
    receiver.start(url)
    application.run()
}
