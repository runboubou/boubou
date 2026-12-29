#import <AppKit/AppKit.h>

// AppKit tints the opaque strokes, eye and beak tip to match the menu bar.
static NSImage *BouBouMenuIcon(const void *svg, size_t length) {
    NSData *data = [NSData dataWithBytes:svg length:length];
    NSImage *icon = [[NSImage alloc] initWithData:data];
    icon.template = YES;
    return icon ?: [NSImage imageWithSystemSymbolName:@"bird" accessibilityDescription:nil];
}
