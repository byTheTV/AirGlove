#include <Wire.h>

namespace {
constexpr int sdaPin = 5;
constexpr int sclPin = 4;
constexpr uint8_t muxAddress = 0x70;
constexpr size_t muxChannelCount = 8;
constexpr uint8_t pageReg = 0x07;
constexpr uint8_t chipIdReg = 0x00;
constexpr uint8_t selfTestResultReg = 0x36;
constexpr uint8_t systemErrorReg = 0x3A;
constexpr uint8_t modeReg = 0x3D;
constexpr uint8_t powerReg = 0x3E;
constexpr uint8_t triggerReg = 0x3F;
constexpr uint8_t dataReg = 0x08;
constexpr uint8_t chipId = 0xA0;
constexpr uint8_t amgMode = 0x07;
constexpr uint8_t clockSelectBit = 0x80;
constexpr uint8_t selfTestBit = 0x01;
constexpr const char* positions[] = {
    "hand", "thumb", "index", "middle", "ring", "pinky"
};
constexpr size_t sensorCount = sizeof(positions) / sizeof(positions[0]);
uint8_t addresses[muxChannelCount] = {};
bool busReady = false;
constexpr uint32_t standardClockHz = 100000;
constexpr uint32_t fastClockHz = 400000;
constexpr unsigned long monitorPeriodMs = 12;
constexpr unsigned long diagnosticPeriodMs = 250;
unsigned long lastMonitorRequest = 0;
bool monitoring = false;
bool fastBus = false;
bool muxReady = false;
enum class RecoveryPhase { Idle, Power, Mode, Verify };
struct Recovery {
    uint8_t address = 0;
    uint8_t failures = 0;
    RecoveryPhase phase = RecoveryPhase::Idle;
    unsigned long next = 0;
};
Recovery recovery[muxChannelCount];

const char* channelLabel(size_t channel) {
    return channel < sensorCount ? positions[channel] : "reserve";
}

bool selectChannels(uint8_t mask) {
    Wire.beginTransmission(muxAddress);
    Wire.write(mask);
    return Wire.endTransmission() == 0;
}

bool restartBus() {
    if (busReady) {
        Wire.end();
    }
    fastBus = false;
    pinMode(sdaPin, OUTPUT_OPEN_DRAIN);
    pinMode(sclPin, OUTPUT_OPEN_DRAIN);
    digitalWrite(sdaPin, HIGH);
    digitalWrite(sclPin, HIGH);
    delayMicroseconds(10);
    // A target interrupted in the middle of a byte may still be driving SDA.
    for (unsigned i = 0; i < 9 && !digitalRead(sdaPin) && digitalRead(sclPin); ++i) {
        digitalWrite(sclPin, LOW);
        delayMicroseconds(10);
        digitalWrite(sclPin, HIGH);
        delayMicroseconds(10);
    }
    if (digitalRead(sclPin)) {
        digitalWrite(sclPin, LOW);
        digitalWrite(sdaPin, LOW);
        delayMicroseconds(10);
        digitalWrite(sclPin, HIGH);
        delayMicroseconds(10);
        digitalWrite(sdaPin, HIGH);
    }
    pinMode(sdaPin, INPUT);
    pinMode(sclPin, INPUT);
    busReady = Wire.begin(sdaPin, sclPin, standardClockHz);
    if (!busReady) {
        return false;
    }
    Wire.setTimeOut(50);
    return selectChannels(0);
}

bool writeRegister(uint8_t address, uint8_t reg, uint8_t value) {
    Wire.beginTransmission(address);
    Wire.write(reg);
    Wire.write(value);
    return Wire.endTransmission() == 0;
}

bool readRegisters(uint8_t address, uint8_t reg, uint8_t* data, size_t count) {
    Wire.beginTransmission(address);
    Wire.write(reg);
    if (Wire.endTransmission(false) != 0 ||
        Wire.requestFrom(address, count) != count) {
        return false;
    }
    for (size_t i = 0; i < count; ++i) {
        data[i] = Wire.read();
    }
    return true;
}

bool configureSensor(uint8_t address) {
    if (!writeRegister(address, modeReg, 0x00)) { // CONFIGMODE
        return false;
    }
    delay(25);
    if (!writeRegister(address, powerReg, 0x00)) { // Normal power
        return false;
    }
    delay(10);
    if (!writeRegister(address, modeReg, amgMode)) {
        return false;
    }
    delay(20);
    uint8_t mode = 0;
    return readRegisters(address, modeReg, &mode, 1) && (mode & 0x0F) == amgMode;
}

void scanSensors() {
    for (size_t i = 0; i < muxChannelCount; ++i) {
        addresses[i] = 0;
        recovery[i] = {};
        recovery[i].next = millis();
    }
    muxReady = (busReady && selectChannels(0)) || restartBus();
    if (!muxReady) {
        Serial.println("FAIL TCA9548A at 0x70. Check 3V3, GND, SDA and SCL.");
        return;
    }
    Serial.println("OK TCA9548A at 0x70");
    unsigned detected = 0;
    for (size_t i = 0; i < muxChannelCount; ++i) {
        const bool reserve = i >= sensorCount;
        Serial.printf("CH%u %-7s ", unsigned(i), channelLabel(i));
        if (!selectChannels(1u << i)) {
            Serial.println("FAIL mux channel select");
            continue;
        }
        bool validId = false;
        for (uint8_t address = 0x28; address <= 0x29; ++address) {
            uint8_t id = 0;
            if (!writeRegister(address, pageReg, 0) ||
                !readRegisters(address, chipIdReg, &id, 1)) {
                continue;
            }
            if (id != chipId) {
                Serial.printf("0x%02X CHIP_ID=0x%02X (expected 0xA0) ",
                              unsigned(address), unsigned(id));
                continue;
            }
            validId = true;
            if (configureSensor(address)) {
                addresses[i] = address;
                recovery[i].address = address;
                if (!reserve) {
                    ++detected;
                }
                Serial.printf("OK BNO055 at 0x%02X\n", unsigned(address));
                break;
            }
        }
        if (!addresses[i]) {
            if (validId) {
                Serial.println("FAIL sensor configuration");
            } else {
                Serial.println(reserve ? "BNO055 not found at 0x28/0x29" :
                                         "FAIL BNO055 not found at 0x28/0x29");
            }
        }
    }
    selectChannels(0);
    Serial.printf("Configured: %u/%u. Send r to rescan.\n",
                  detected, unsigned(sensorCount));
}

void testSensor(size_t channel) {
    const uint8_t address = addresses[channel];
    Serial.printf("CH%u BIST ", unsigned(channel));
    if (!address) {
        Serial.println("SKIP no configured BNO055. Send r to rescan.");
        return;
    }
    if (!selectChannels(1u << channel)) {
        Serial.println("FAIL mux channel select");
        selectChannels(0);
        return;
    }

    uint8_t trigger = 0;
    uint8_t result = 0;
    uint8_t error = 0;
    bool readResult = false;
    if (writeRegister(address, modeReg, 0x00)) { // CONFIGMODE
        delay(25);
        if (readRegisters(address, triggerReg, &trigger, 1) &&
            writeRegister(address, triggerReg, (trigger & clockSelectBit) | selfTestBit)) {
            delay(450); // Bosch specifies at least 400 ms before reading SYS_ERR.
            readResult = readRegisters(address, systemErrorReg, &error, 1) &&
                         readRegisters(address, selfTestResultReg, &result, 1);
        }
    }
    const bool restored = configureSensor(address);
    if (!restored) {
        addresses[channel] = 0;
    }
    selectChannels(0);

    if (readResult) {
        Serial.printf("ACC=%s GYR=%s MAG=%s ST_RESULT=0x%02X SYS_ERR=0x%02X ",
                      result & 0x01 ? "PASS" : "FAIL",
                      result & 0x04 ? "PASS" : "FAIL",
                      result & 0x02 ? "PASS" : "FAIL",
                      unsigned(result), unsigned(error));
    } else {
        Serial.print("FAIL I2C self-test transaction ");
    }
    Serial.println(restored ? "AMG restored" : "FAIL AMG restore. Send r to rescan.");
}

int signedWord(const uint8_t* bytes) {
    const uint16_t raw = bytes[0] | (uint16_t(bytes[1]) << 8);
    return raw < 0x8000 ? int(raw) : int(raw) - 0x10000;
}

void recoverChannel(size_t i, unsigned long now) {
    auto& state = recovery[i];
    if (static_cast<int32_t>(now - state.next) < 0) {
        return;
    }
    if (!selectChannels(1u << i)) {
        state.phase = RecoveryPhase::Idle;
        state.next = now + 1500;
        return;
    }
    if (state.phase == RecoveryPhase::Idle) {
        uint8_t id = 0;
        const uint8_t first = state.address ? state.address : 0x28;
        const uint8_t last = state.address ? first : 0x29;
        for (uint8_t address = first; address <= last; ++address) {
            if (readRegisters(address, chipIdReg, &id, 1) && id == chipId &&
                writeRegister(address, modeReg, 0x00)) {
                state.address = address;
                state.phase = RecoveryPhase::Power;
                state.next = now + 30;
                return;
            }
        }
    } else if (state.phase == RecoveryPhase::Power) {
        if (writeRegister(state.address, pageReg, 0) && writeRegister(state.address, powerReg, 0)) {
            state.phase = RecoveryPhase::Mode;
            state.next = now + 15;
            return;
        }
    } else if (state.phase == RecoveryPhase::Mode) {
        if (writeRegister(state.address, modeReg, amgMode)) {
            state.phase = RecoveryPhase::Verify;
            state.next = now + 50;
            return;
        }
    } else {
        uint8_t mode = 0;
        if (readRegisters(state.address, modeReg, &mode, 1) && (mode & 0x0F) == amgMode) {
            addresses[i] = state.address;
            state.failures = 0;
            state.phase = RecoveryPhase::Idle;
            return;
        }
    }
    state.phase = RecoveryPhase::Idle;
    state.next = now + 1500;
}

void printReadings(unsigned long stamp) {
    // At most eight 100-byte ASCII lines plus a sweep boundary.
    char buffer[832];
    size_t used = 0;
    for (size_t i = 0; i < muxChannelCount; ++i) {
        if (!addresses[i]) {
            continue;
        }
        uint8_t data[18]; // Page 0: ACC, MAG, GYR, six bytes each.
        const auto readChannel = [&]() {
            return selectChannels(1u << i) && readRegisters(addresses[i], dataReg, data, sizeof(data)) &&
                (signedWord(data) || signedWord(data + 2) || signedWord(data + 4));
        };
        bool ok = readChannel();
        if (!ok && fastBus) {
            Wire.setClock(standardClockHz);
            fastBus = false;
            ok = readChannel();
        }
        if (ok) {
            recovery[i].failures = 0;
            used += snprintf(
                buffer + used, sizeof(buffer) - used,
                "CH%u %-7s ACC=(%d,%d,%d) GYR=(%d,%d,%d) MAG=(%d,%d,%d)\n",
                unsigned(i), channelLabel(i),
                signedWord(data), signedWord(data + 2), signedWord(data + 4),
                signedWord(data + 12), signedWord(data + 14), signedWord(data + 16),
                signedWord(data + 6), signedWord(data + 8), signedWord(data + 10));
        } else {
            used += snprintf(buffer + used, sizeof(buffer) - used, "CH%u %-7s FAIL I2C read\n",
                             unsigned(i), channelLabel(i));
            if (++recovery[i].failures >= 3) {
                addresses[i] = 0;
                recovery[i].next = stamp + 100;
            }
        }
    }
    if (used > 0) {
        selectChannels(0);
        used += snprintf(buffer + used, sizeof(buffer) - used, "#FRAME %lu\n", stamp);
        Serial.write(reinterpret_cast<const uint8_t*>(buffer), used);
    }
}
} // namespace

void setup() {
    Serial.begin(115200);
    delay(1000); // Allow the BNO055 units to finish booting.
    Serial.println("\nAirGlove diagnostics. Send r to rescan.");
    scanSensors();
}

void loop() {
    while (Serial.available()) {
        const int command = Serial.read();
        if (command == 'r' || command == 'R') {
            if (fastBus) {
                Wire.setClock(standardClockHz);
                fastBus = false;
            }
            monitoring = false;
            scanSensors();
        } else if (command == 'f') {
            lastMonitorRequest = millis();
            if (!monitoring && busReady) {
                fastBus = Wire.setClock(fastClockHz);
            }
            monitoring = true;
        } else if (command >= '0' && command < '0' + int(muxChannelCount)) {
            testSensor(size_t(command - '0'));
        }
    }
    static unsigned long lastRead = 0;
    const unsigned long now = millis();
    if (now - lastMonitorRequest >= 4000) {
        if (fastBus) {
            Wire.setClock(standardClockHz);
            fastBus = false;
        }
        monitoring = false;
    }
    if (now - lastRead >= (monitoring ? monitorPeriodMs : diagnosticPeriodMs)) {
        lastRead = now;
        if (!muxReady) {
            static unsigned long lastRetry = 0;
            if (monitoring && now - lastRetry >= 1500) {
                lastRetry = now;
                scanSensors();
            }
            delay(1);
            return;
        }
        printReadings(now);
        // One background operation per sweep, so a missing channel doesn't pause the others.
        static size_t probe = 0;
        if (busReady && !addresses[probe] && (monitoring || recovery[probe].address)) {
            recoverChannel(probe, millis());
        }
        probe = (probe + 1) % muxChannelCount;
        bool configured = false;
        for (const uint8_t address : addresses) {
            configured |= address != 0;
        }
        if (!configured && !selectChannels(0)) {
            muxReady = false;
        }
    }
    delay(1);
}
