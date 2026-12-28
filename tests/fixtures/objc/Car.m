#import "Motor.h"

@interface Car : NSObject
@property (nonatomic, strong) Motor *motor;
@property int width, height;
- (void)drive;
- (void)go;
@end

@implementation Car
- (void)drive { [self go]; [self.motor startWithSpeed:3]; }
- (void)go { [self.motor boost]; }
@end
